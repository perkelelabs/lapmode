mod acpi_event;
mod cgroup;
mod config;
mod energy;
mod linux;
mod policy;
mod power_limit;
mod reclaim;
mod topology;
mod tui;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::time::{Duration, Instant};

use config::{
    Config, PlatformProfileHotkeyMode, PowerProfile, VipOverrides, normalize_vip_pattern,
    parse_duration_secs, parse_duration_uncapped,
};
use energy::{
    BatteryStatus, EnergyTracker, TelemetryHistory, app_group_name, format_duration, rapl_delta_uj,
};
use linux::{EventWatcher, InputIdleMonitor, ProcScanCache, WakeEvent};
use policy::{
    FocusTarget, OrphanedHoldTracker, PolicyState, ProcessClass, RuntimeOverlays, ThreadKey,
    classify_processes,
};
use topology::{CpuPool, CpuTopology, format_cpu_list};

const DEFAULT_CONFIG_PATH: &str = "/etc/lapmode/config.toml";
const OVERRIDE_FILENAME: &str = "vip-override.toml";
const ENERGY_HISTORY_PATH: &str = "/var/lib/lapmode/history.tsv";

/// How often a focused terminal is checked for a switched tab or a new foreground command.
const TERMINAL_CHECK_MS: u64 = 1500;

fn main() {
    // Allow piping CLI output (e.g. `lapmode status | head`) without Rust SIGPIPE panics.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        run_status(DEFAULT_CONFIG_PATH);
        return;
    }

    match args[1].as_str() {
        "help" | "-h" | "--help" => print_usage(),
        "--" | "--full" | "--vip" | "--vip-only" => run_boosted(&args[1..]),
        "run" => run_boosted(&args[2..]),
        "status" => {
            let cfg_path = parse_config_flag(&args[2..]);
            run_status(&cfg_path);
        }
        "energy" | "battery" => run_energy(),
        "monitor" | "watch" | "top" => {
            let cfg_path = parse_config_flag(&args[2..]);
            run_monitor_cmd(&cfg_path);
        }
        "check" => {
            let cfg_path = parse_config_flag(&args[2..]);
            run_check(&cfg_path);
        }
        "daemon" => {
            let cfg_path = parse_config_flag(&args[2..]);
            run_daemon(&cfg_path);
        }
        "turbo" => run_turbo(&args[2..]),
        "toggle" => run_toggle(),
        "profile" => run_profile(&args[2..]),
        "boost" => run_boost(&args[2..]),
        "vip" => run_vip(&args[2..]),
        "focus" => run_focus_cmd(&args[2..]),
        other => {
            eprintln!(
                "lapmode: unknown command '{other}' (use `lapmode -- <cmd>` to boost a command)"
            );
            print_usage();
            process::exit(2);
        }
    }
}

fn parse_config_flag(args: &[String]) -> String {
    let mut cfg = DEFAULT_CONFIG_PATH.to_string();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--config" || args[i] == "-c" {
            if i + 1 < args.len() {
                cfg = args[i + 1].clone();
                i += 2;
                continue;
            }
            eprintln!("error: --config requires a path");
            process::exit(2);
        }
        i += 1;
    }
    cfg
}

fn print_usage() {
    println!("lapmode - Focus-Follows-Power hybrid CPU steering for Linux laptops");
    println!();
    println!("Usage:");
    println!("  lapmode -- <CMD...>                      Run a command at full speed (zero sudo)");
    println!(
        "  lapmode --full -- <CMD...>               Run a command with all-core Full Send lease"
    );
    println!(
        "  lapmode boost <PID|NAME>... [--for 30m]  Prioritize running processes and their children"
    );
    println!("  lapmode boost [list]                     Show prioritized processes");
    println!("  lapmode boost off [PID|NAME]...          Stop prioritizing (all when no target)");
    println!(
        "  lapmode turbo <DURATION|off>             Temporary Full Send across all cores (e.g. 5m, off)"
    );
    println!(
        "  lapmode toggle                           Toggle active power profile (balanced <-> performance)"
    );
    println!(
        "  lapmode profile [MODE]                   Show or switch profile (balanced|performance|power-saver|toggle)"
    );
    println!(
        "  lapmode status [--config PATH]           Show active profile, focus target, battery, CPU MHz & EPP"
    );
    println!(
        "  lapmode monitor [--config PATH]          Live colorful dashboard of core MHz, power, and transitions"
    );
    println!(
        "  lapmode energy                           Show battery ETA, RAPL power breakdown, and top app consumers"
    );
    println!(
        "  lapmode vip                              Interactive arrow-key picker for always-VIP apps"
    );
    println!(
        "  lapmode check  [--config PATH]           Show per-process classification, CPU affinity, uclamp"
    );
    println!(
        "  lapmode vip [list|add|remove] [--save]   Manage optional always-VIP background exceptions"
    );
    println!(
        "  lapmode focus <PID> [TOKENS...]          Report focused window to daemon (for compositor hooks)"
    );
    println!(
        "  lapmode daemon [--config PATH]           Run steering daemon (typically via lapmode.service)"
    );
}

fn override_path_for(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("/etc/lapmode"))
        .join(OVERRIDE_FILENAME)
}

fn load_config(path: &str) -> Config {
    if Path::new(path).exists() {
        match fs::read_to_string(path) {
            Ok(raw) => match Config::parse_toml(&raw) {
                Ok(cfg) => return cfg,
                Err(e) => {
                    eprintln!("lapmode: error parsing {path}: {e}; using defaults");
                }
            },
            Err(e) => {
                eprintln!("lapmode: error reading {path}: {e}; using defaults");
            }
        }
    }
    Config::default()
}

fn load_overrides(config_path: &str) -> VipOverrides {
    let path = override_path_for(config_path);
    match fs::read_to_string(&path) {
        Ok(raw) => VipOverrides::parse(&raw),
        Err(_) => VipOverrides::default(),
    }
}

fn save_overrides(config_path: &str, ov: &VipOverrides) -> Result<(), String> {
    let path = override_path_for(config_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    fs::write(&path, ov.serialize()).map_err(|e| format!("write {}: {e}", path.display()))
}

fn run_boosted(args: &[String]) {
    let mut force_full = false;
    let mut force_vip = false;
    let mut cmd_start = 0;

    while cmd_start < args.len() {
        match args[cmd_start].as_str() {
            "--full" => {
                force_full = true;
                cmd_start += 1;
            }
            "--vip" | "--vip-only" => {
                force_vip = true;
                cmd_start += 1;
            }
            "--" => {
                cmd_start += 1;
                break;
            }
            _ => break,
        }
    }

    if cmd_start >= args.len() {
        eprintln!("Usage: lapmode [--full] -- <command> [args...]");
        process::exit(2);
    }

    let program = &args[cmd_start];
    let cmd_args = &args[cmd_start + 1..];

    // Container builders (podman/docker) spawn worker processes via conmon/systemd outside
    // our direct child tree, so default to a scoped full-core lease unless --vip was requested.
    let prog_base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    let use_full = force_full || (!force_vip && matches!(prog_base, "podman" | "docker"));

    let my_pid = process::id();
    let reg_cmd = if use_full {
        format!("FULL_LEASE {my_pid}")
    } else {
        format!("BOOST_PID {my_pid}")
    };
    let unreg_cmd = if use_full {
        format!("UNFULL_LEASE {my_pid}")
    } else {
        format!("UNBOOST_PID {my_pid}")
    };

    let registered = match linux::send_control_command(&reg_cmd) {
        Ok(resp) if resp.starts_with("OK") => true,
        Ok(resp) => {
            eprintln!("lapmode: daemon warning ({resp}); running command normally");
            false
        }
        Err(e) => {
            eprintln!("lapmode: {e}; running command normally");
            false
        }
    };

    let status = Command::new(program).args(cmd_args).status();

    if registered {
        let _ = linux::send_control_command(&unreg_cmd);
    }

    match status {
        Ok(st) => process::exit(st.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("lapmode: failed to exec '{program}': {e}");
            process::exit(127);
        }
    }
}

/// Live boosts as `(pid, remaining secs)`, where `0` means until the process exits.
pub(crate) fn parse_boosts(status_json: &str) -> Vec<(i32, u64)> {
    extract_json_string_array(status_json, "boosts")
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| {
            let (pid, secs) = entry.split_once(':')?;
            Some((pid.parse().ok()?, secs.parse().ok()?))
        })
        .collect()
}

fn boost_lifetime(secs: u64) -> String {
    if secs == 0 {
        "until it exits".into()
    } else {
        format!("for {secs}s")
    }
}

/// `lapmode boost`: prioritize processes that are already running.
fn run_boost(args: &[String]) {
    let fail = |msg: String| -> ! {
        eprintln!("lapmode: {msg}");
        process::exit(1);
    };
    let usage = |msg: &str| -> ! {
        eprintln!("lapmode: {msg}");
        eprintln!("Usage: lapmode boost <pid|name>... [--for <duration>]");
        eprintln!("       lapmode boost [list]");
        eprintln!("       lapmode boost off [pid|name]...");
        process::exit(2);
    };

    let mut targets: Vec<&str> = Vec::new();
    let mut secs = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--for" => match it.next().map(|d| parse_duration_uncapped(d)) {
                Some(Ok(s)) if s > 0 => secs = Some(s),
                Some(Err(e)) => usage(&e),
                _ => usage("--for requires a duration such as 30m"),
            },
            a if a.starts_with('-') => usage(&format!("unknown option '{a}'")),
            a => targets.push(a),
        }
    }
    let sub = targets.first().copied().unwrap_or("list");
    if secs.is_some() && matches!(sub, "list" | "off") {
        usage("--for needs a process to boost");
    }

    let procs = linux::scan_processes();
    let mut failed = false;
    if matches!(sub, "list" | "off") {
        let live = linux::send_control_command("STATUS").unwrap_or_else(|e| fail(e));
        let boosts = parse_boosts(&live);
        let name_of = |pid: i32| {
            procs
                .iter()
                .find(|p| p.pid == pid)
                .map_or("?", |p| p.comm.as_str())
        };
        if sub == "list" {
            if boosts.is_empty() {
                println!("lapmode: no boosted processes");
            }
            for (pid, secs) in boosts {
                println!("{pid:<8} {:<18} {}", name_of(pid), boost_lifetime(secs));
            }
            return;
        }
        let boosted: Vec<policy::ProcessSnapshot> = procs
            .iter()
            .filter(|p| boosts.iter().any(|(pid, _)| *pid == p.pid))
            .cloned()
            .collect();
        let mut pids: Vec<i32> = Vec::new();
        if targets.len() == 1 {
            pids.extend(boosts.iter().map(|(pid, _)| *pid));
        }
        for target in &targets[1..] {
            let found = policy::resolve_boost_target(&boosted, target);
            if found.is_empty() {
                eprintln!("lapmode: '{target}' is not boosted");
                failed = true;
            }
            pids.extend(found.iter().map(|p| p.pid));
        }
        for pid in pids {
            match linux::send_control_command(&format!("UNBOOST_PID {pid}")) {
                Ok(resp) if resp.starts_with("OK") => {
                    println!("lapmode: {} ({pid}) is no longer boosted", name_of(pid));
                }
                Ok(e) | Err(e) => {
                    eprintln!("lapmode: cannot unboost {pid}: {e}");
                    failed = true;
                }
            }
        }
    } else {
        let uid = unsafe { libc::getuid() };
        let secs = secs.unwrap_or(0);
        let mut found: Vec<&policy::ProcessSnapshot> = Vec::new();
        for target in targets {
            let all = policy::resolve_boost_target(&procs, target);
            let own: Vec<_> = all
                .iter()
                .copied()
                .filter(|p| p.pid != process::id() as i32 && linux::peer_owns_pid(uid, p.pid))
                .collect();
            if own.is_empty() {
                if all.is_empty() {
                    eprintln!("lapmode: no process matches '{target}'");
                } else {
                    eprintln!("lapmode: '{target}' belongs to another user");
                }
                failed = true;
            }
            found.extend(own);
        }
        for p in found {
            match linux::send_control_command(&format!("BOOST_PID {} {secs}", p.pid)) {
                Ok(resp) if resp.starts_with("OK") => {
                    println!(
                        "lapmode: boosting {} ({}) {}",
                        p.comm,
                        p.pid,
                        boost_lifetime(secs)
                    );
                }
                Ok(e) | Err(e) => {
                    eprintln!("lapmode: cannot boost {}: {e}", p.pid);
                    failed = true;
                }
            }
        }
    }
    if failed {
        process::exit(1);
    }
}

fn run_turbo(args: &[String]) {
    let dur = args.first().map(|s| s.as_str()).unwrap_or("5m");
    let secs = match parse_duration_secs(dur) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("lapmode: {e}");
            process::exit(2);
        }
    };
    match linux::send_control_command(&format!("TURBO {secs}")) {
        Ok(resp) if resp.starts_with("OK") => {
            if secs == 0 {
                println!("lapmode: Full Send turbo cancelled (returned to active profile)");
            } else {
                println!("lapmode: Full Send turbo active for {secs}s");
            }
        }
        Ok(resp) => {
            eprintln!("lapmode: error: {resp}");
            process::exit(1);
        }
        Err(e) => {
            eprintln!("lapmode: {e}");
            process::exit(1);
        }
    }
}

fn send_profile_command(target: &str) {
    match linux::send_control_command(&format!("PROFILE {target}")) {
        Ok(resp) if resp.starts_with("OK") => {
            let prof = resp.strip_prefix("OK").unwrap_or("").trim();
            if prof.is_empty() {
                println!("lapmode: profile updated");
            } else {
                println!("lapmode: active profile -> {prof}");
            }
        }
        Ok(resp) => {
            eprintln!("lapmode: error: {resp}");
            process::exit(1);
        }
        Err(e) => {
            eprintln!("lapmode: {e}");
            process::exit(1);
        }
    }
}

fn run_toggle() {
    send_profile_command("toggle");
}

fn run_profile(args: &[String]) {
    let Some(target) = args.first() else {
        if let Ok(live) = linux::send_control_command("STATUS")
            && let Some(base) = extract_json_string(&live, "base_profile")
        {
            let eff =
                extract_json_string(&live, "effective_profile").unwrap_or_else(|| base.clone());
            if eff != base {
                println!("lapmode: base={base}, effective={eff}");
            } else {
                println!("lapmode: {base}");
            }
            return;
        }
        let (base, _) = linux::read_active_profile();
        println!("lapmode: {}", base.as_str());
        return;
    };
    send_profile_command(target);
}

fn run_focus_cmd(args: &[String]) {
    let Some(pid_raw) = args.first() else {
        eprintln!("Usage: lapmode focus <pid_or_0> [token1 token2 ...]");
        process::exit(2);
    };
    let pid: i32 = pid_raw.parse().unwrap_or(0);
    let mut wire = format!("FOCUS {pid}");
    for tok in args.iter().skip(1) {
        if let Ok(norm) = normalize_vip_pattern(tok) {
            wire.push(' ');
            wire.push_str(&norm);
        }
    }
    match linux::send_control_command(&wire) {
        Ok(resp) if resp.starts_with("OK") => {}
        Ok(resp) => {
            eprintln!("lapmode: error: {resp}");
            process::exit(1);
        }
        Err(e) => {
            eprintln!("lapmode: {e}");
            process::exit(1);
        }
    }
}

fn run_vip(args: &[String]) {
    let want_json = args.iter().any(|a| a == "--json");
    let sub = args
        .first()
        .filter(|a| !a.starts_with('-'))
        .map(|s| s.as_str());

    // Bare `lapmode vip` on an interactive terminal launches the arrow-key TUI picker!
    if sub.is_none() && !want_json && tui::is_interactive_tty() {
        let cfg = load_config(DEFAULT_CONFIG_PATH);
        let ov = RuntimeOverlays {
            persisted: load_overrides(DEFAULT_CONFIG_PATH),
            ..Default::default()
        };
        let live_json = linux::send_control_command("STATUS").ok();
        let always_vip = live_json
            .as_deref()
            .and_then(|j| extract_json_string_array(j, "always_vip"))
            .unwrap_or_else(|| ov.always_vip_patterns(&cfg));
        let focused = live_json
            .as_deref()
            .and_then(|j| extract_json_string(j, "focused"));
        if let Err(e) = tui::run_interactive_vip(&cfg, &ov, focused.as_deref(), &always_vip) {
            eprintln!("lapmode: interactive vip error: {e}");
            process::exit(1);
        }
        return;
    }

    let sub = sub.unwrap_or("list");
    match sub {
        "list" => {
            let live_json = linux::send_control_command("STATUS").ok();
            if want_json && let Some(json) = live_json {
                println!("{json}");
                return;
            }

            let cfg = load_config(DEFAULT_CONFIG_PATH);
            let always_vip: Vec<String> = live_json
                .as_deref()
                .and_then(|j| extract_json_string_array(j, "always_vip"))
                .unwrap_or_else(|| {
                    let mut ov = RuntimeOverlays::default();
                    ov.persisted = load_overrides(DEFAULT_CONFIG_PATH);
                    ov.always_vip_patterns(&cfg)
                });
            let focus_active = live_json
                .as_deref()
                .map(|j| j.contains("\"focus_active\":true"))
                .unwrap_or(false);
            let focused = live_json
                .as_deref()
                .and_then(|j| extract_json_string(j, "focused"));

            if focus_active {
                println!(
                    "Focus mode     : active (currently focused: {})",
                    focused.as_deref().unwrap_or("none")
                );
            } else {
                println!(
                    "Focus mode     : fallback (using fallback_vip until focus bridge connects)"
                );
            }
            println!();
            if always_vip.is_empty() {
                println!("Always-VIP apps: (none; foreground window is boosted automatically)");
            } else {
                println!("Always-VIP apps ({}):", always_vip.len());
                for pat in &always_vip {
                    println!("  {pat}");
                }
            }
            if !cfg.vip_desktop.is_empty() {
                println!();
                println!("Desktop VIP (non-inheriting):");
                println!("  {}", cfg.vip_desktop.join(", "));
            }
            println!();
            println!("Boost a command : lapmode -- <cmd>");
            println!("Boost a process : lapmode boost <pid|name>");
            println!("Pin background  : lapmode vip add <app> [--save]");
        }
        "add" | "remove" => {
            let Some(app) = args.get(1) else {
                eprintln!("Usage: lapmode vip {sub} <app> [--save]");
                process::exit(2);
            };
            let norm = match normalize_vip_pattern(app) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("lapmode: {e}");
                    process::exit(2);
                }
            };
            let save = args.iter().skip(2).any(|a| a == "--save" || a == "-s");
            let wire = if sub == "add" {
                if save {
                    format!("VIP_ADD {norm} save")
                } else {
                    format!("VIP_ADD {norm}")
                }
            } else if save {
                format!("VIP_REMOVE {norm} save")
            } else {
                format!("VIP_REMOVE {norm}")
            };

            match linux::send_control_command(&wire) {
                Ok(resp) if resp.starts_with("OK") => {
                    let scope = if save {
                        "saved permanently"
                    } else {
                        "active for this session"
                    };
                    println!("lapmode: always-VIP {sub} '{norm}' ({scope})");
                }
                Ok(resp) => {
                    eprintln!("lapmode: error: {resp}");
                    process::exit(1);
                }
                Err(e) => {
                    eprintln!("lapmode: {e}");
                    process::exit(1);
                }
            }
        }
        other => {
            eprintln!("lapmode: unknown vip subcommand '{other}' (expected list, add, remove)");
            process::exit(2);
        }
    }
}

fn run_monitor_cmd(config_path: &str) {
    let cfg = load_config(config_path);
    let ov = RuntimeOverlays {
        persisted: load_overrides(config_path),
        ..Default::default()
    };
    let topo = linux::detect_topology();
    if let Err(e) = tui::run_monitor(&cfg, &ov, &topo) {
        eprintln!("lapmode: monitor error: {e}");
        process::exit(1);
    }
}

fn run_energy() {
    match linux::send_control_command_multiline("ENERGY") {
        Ok(report) if !report.trim().is_empty() => {
            print!("{report}");
        }
        _ => {
            // Fallback when daemon is offline: show live battery readout from sysfs
            let bat = linux::read_battery_sample();
            let rapl = linux::read_rapl_sample();
            let mut tracker = EnergyTracker::default();
            tracker.record_sample(linux::unix_now_secs(), bat, rapl, &[], &HashMap::new());
            print!("{}", tracker.format_report(linux::unix_now_secs()));
            println!(
                "(lapmode.service offline: per-app RAPL attribution requires the running daemon)"
            );
        }
    }
}

fn run_status(config_path: &str) {
    let cfg = load_config(config_path);
    let mut ov = RuntimeOverlays {
        persisted: load_overrides(config_path),
        uptime_ticks: linux::read_uptime_ticks(),
        ..Default::default()
    };

    let topo = linux::detect_topology();
    let (base_profile, raw_profile) = linux::read_active_profile();
    let no_turbo = linux::read_no_turbo();
    let cpus = linux::read_cpu_runtime_status(&topo);

    let live_info = linux::send_control_command("STATUS").ok();
    let turbo_secs = live_info
        .as_deref()
        .and_then(|j| extract_json_u64(j, "turbo_remaining_secs"))
        .unwrap_or(0);
    let full_leases = live_info
        .as_deref()
        .and_then(|j| extract_json_u64(j, "full_leases"))
        .unwrap_or(0);
    let active_vt = live_info
        .as_deref()
        .and_then(|j| extract_json_string(j, "active_vt"))
        .or_else(linux::read_active_vt);
    let vt_performance = live_info
        .as_deref()
        .map(|j| j.contains("\"vt_performance\":true"))
        .unwrap_or_else(|| {
            active_vt
                .as_deref()
                .is_some_and(|v| cfg.is_performance_vt(v))
        });
    let vt_focus_active = live_info
        .as_deref()
        .map(|j| j.contains("\"vt_focus\":true"))
        .unwrap_or(false);
    let focus_active = live_info
        .as_deref()
        .map(|j| j.contains("\"focus_active\":true"))
        .unwrap_or(false);
    let input_idle = live_info
        .as_deref()
        .map(|j| j.contains("\"input_idle\":true"))
        .unwrap_or(false);
    let idle_media_keep = live_info
        .as_deref()
        .map(|j| j.contains("\"idle_media_keep\":true"))
        .unwrap_or(false);
    let idle_quiet_raw = live_info
        .as_deref()
        .map(|j| j.contains("\"idle_quiet\":true"));
    let focused = live_info
        .as_deref()
        .and_then(|j| extract_json_string(j, "focused"));

    let active_vt_session = active_vt.as_deref().and_then(linux::find_vt_session);
    if !vt_focus_active
        && focus_active
        && let Some(vt) = active_vt.clone()
    {
        ov.focus_bridge_vts.insert(vt);
    }
    ov.update_active_vt_state(active_vt.clone(), active_vt_session, &cfg);

    let procs = linux::scan_processes();
    if focus_active {
        ov.focus_active = true;
        ov.user_input_idle = input_idle;
        ov.idle_media_keep = idle_media_keep;
        if let Some(tokens) = live_info
            .as_deref()
            .and_then(|j| extract_json_string_array(j, "vip_patterns"))
        {
            ov.current_focus = Some(FocusTarget { pid: None, tokens });
        }
        if policy::is_focused_terminal(&ov) && ov.is_focus_boost_active() {
            let eligible = policy::eligible_terminal_pty_minors(&procs);
            let empty = std::collections::HashSet::new();
            ov.active_pty_minors = linux::resolve_active_pty_minors(&empty, &eligible);
        }
    }
    ov.drm_client_pids = linux::scan_drm_client_pids(&procs);
    if let Some(live) = live_info.as_deref() {
        ov.boosted_pids = parse_boosts(live).into_iter().map(|(pid, _)| pid).collect();
    }

    let on_ac = linux::is_on_ac_power();
    let effective_profile = live_info
        .as_deref()
        .and_then(|j| extract_json_string(j, "effective_profile"))
        .and_then(|s| PowerProfile::parse_any(&s))
        .unwrap_or_else(|| {
            if !(linux::is_lid_closed() && !on_ac)
                && (vt_performance || turbo_secs > 0 || full_leases > 0)
            {
                PowerProfile::Performance
            } else {
                base_profile
            }
        });
    let s = cfg.profile_settings_for(effective_profile, on_ac);
    let idle_quiet = idle_quiet_raw.unwrap_or(
        input_idle && !idle_media_keep && effective_profile != PowerProfile::Performance,
    );
    let live_bg_pool = live_info
        .as_deref()
        .and_then(|j| extract_json_string(j, "bg_pool"))
        .and_then(|p| CpuPool::parse(&p).ok())
        .unwrap_or_else(|| {
            policy::resolve_other_cpus(effective_profile, on_ac, idle_quiet, None, &cfg)
        });
    let live_vip_pool = if idle_quiet && effective_profile != PowerProfile::Performance {
        CpuPool::Eff
    } else {
        s.vip_cpus
    };
    let live_vip_uclamp_min = if idle_quiet && effective_profile != PowerProfile::Performance {
        0
    } else {
        s.vip_uclamp_min
    };

    if effective_profile != base_profile {
        let mut reasons = Vec::new();
        if vt_performance {
            reasons.push(format!("vt={}", active_vt.as_deref().unwrap_or("active")));
        }
        if turbo_secs > 0 {
            reasons.push(format!("turbo={turbo_secs}s"));
        }
        if full_leases > 0 {
            reasons.push(format!("leases={full_leases}"));
        }
        println!(
            "Active profile : {} -> FULL SEND OVERRIDE ({})",
            base_profile.as_str(),
            reasons.join(", ")
        );
    } else if effective_profile == PowerProfile::Balanced && on_ac {
        let idle_note = if idle_quiet { ", idle: P-sleep" } else { "" };
        println!(
            "Active profile : balanced (AC++{idle_note}, tuned: {})",
            raw_profile
        );
    } else if idle_quiet {
        println!(
            "Active profile : {} (idle -> P-cores sleeping, tuned: {})",
            base_profile.as_str(),
            raw_profile
        );
    } else {
        println!(
            "Active profile : {} (tuned: {})",
            base_profile.as_str(),
            raw_profile
        );
    }
    println!(
        "Focus tracking : {}",
        if vt_focus_active || ov.is_vt_focus_active() {
            let lbl = focused
                .or_else(|| ov.focus_label())
                .unwrap_or_else(|| active_vt.clone().unwrap_or_else(|| "vt".into()));
            format!("active-vt (foreground: {lbl})")
        } else if focus_active {
            let suffix = if input_idle && idle_media_keep {
                " [input idle -> media kept on P]"
            } else if input_idle {
                " [input idle -> demoted to LP-E]"
            } else {
                ""
            };
            format!(
                "active (focused: {}){suffix}",
                focused.as_deref().unwrap_or("none")
            )
        } else {
            "fallback list (enable GNOME focus bridge for automatic focus-follows-power)"
                .to_string()
        }
    );
    if !cfg.performance_vts.is_empty() {
        let cur_vt = active_vt.as_deref().unwrap_or("unknown");
        let state_tag = if vt_performance { " [ACTIVE]" } else { "" };
        println!(
            "Performance VTs: {} (current: {}){}",
            cfg.performance_vts.join(", "),
            cur_vt,
            state_tag
        );
    }
    let bat = linux::read_battery_sample();
    if bat.present {
        let st = bat.status.unwrap_or(BatteryStatus::Unknown);
        let now_w = bat.power_now_uw as f64 / 1_000_000.0;
        let energy_now_wh = bat.energy_now_uwh as f64 / 1_000_000.0;
        let energy_full_wh = bat.energy_full_uwh as f64 / 1_000_000.0;
        let avg5_w = live_info
            .as_deref()
            .and_then(|j| extract_json_u64(j, "avg5_mw"))
            .map(|mw| mw as f64 / 1000.0)
            .filter(|&w| w > 0.2)
            .unwrap_or(now_w);
        let eta = match st {
            BatteryStatus::Discharging if avg5_w > 0.2 => format!(
                " | ~{} left (@ {:.1} W)",
                format_duration(((energy_now_wh / avg5_w) * 3600.0) as u64),
                avg5_w
            ),
            BatteryStatus::Charging if now_w > 0.5 && energy_full_wh > energy_now_wh => format!(
                " | ~{} to full (+{:.1} W)",
                format_duration((((energy_full_wh - energy_now_wh) / now_w) * 3600.0) as u64),
                now_w
            ),
            _ => String::new(),
        };
        println!(
            "Battery        : {}% {}{}",
            bat.capacity_pct,
            st.as_str(),
            eta
        );
    }
    println!(
        "CPU topology   : {} (P-cores: {}, E/LP-E cores: {})",
        if topo.is_hybrid {
            "hybrid"
        } else {
            "symmetric"
        },
        format_cpu_list(&topo.perf_cpus),
        format_cpu_list(&topo.eff_cpus)
    );
    println!(
        "Turbo boost    : {}",
        match no_turbo {
            Some(false) => "enabled",
            Some(true) => "disabled",
            None => "unknown",
        }
    );
    let live_vip_nice = if idle_quiet && effective_profile != PowerProfile::Performance {
        "orig".to_string()
    } else {
        s.vip_nice.to_string()
    };
    println!(
        "Policy target  : FG/VIP[cpus={}, uclamp={}..{}, nice={}]  BG[cpus={}, uclamp={}..{}, nice={}]",
        live_vip_pool.as_str(),
        live_vip_uclamp_min,
        s.vip_uclamp_max,
        live_vip_nice,
        live_bg_pool.as_str(),
        s.other_uclamp_min,
        s.other_uclamp_max,
        s.other_nice,
    );
    println!();
    println!("Per-CPU state:");
    for c in &cpus {
        let kind = if topo.is_hybrid && topo.eff_cpus.contains(&c.id) {
            "E "
        } else {
            "P "
        };
        let cur_mhz = c.cur_freq_khz.map(|k| k / 1000).unwrap_or(0);
        let max_mhz = c.max_freq_khz.map(|k| k / 1000).unwrap_or(0);
        let epp = c.epp.as_deref().unwrap_or("-");
        println!(
            "  cpu{:<2} [{kind}]  {cur_mhz:>4} / {max_mhz:<4} MHz   epp={epp}",
            c.id
        );
    }

    let classes = classify_processes(&procs, &cfg, &ov);
    let mut vip_groups: BTreeMap<String, usize> = BTreeMap::new();
    let mut other_groups: BTreeMap<String, usize> = BTreeMap::new();
    let mut vip_count = 0usize;
    let mut drm_count = 0usize;
    let mut other_count = 0usize;
    let mut exempt_count = 0usize;

    for p in &procs {
        match classes.get(&p.pid).copied().unwrap_or(ProcessClass::Exempt) {
            ProcessClass::Vip => {
                vip_count += 1;
                let label = p.exe_name.clone().unwrap_or_else(|| p.comm.clone());
                *vip_groups.entry(label).or_default() += 1;
            }
            ProcessClass::BackgroundDrm => {
                drm_count += 1;
                let label = p.exe_name.clone().unwrap_or_else(|| p.comm.clone());
                *other_groups.entry(label).or_default() += 1;
            }
            ProcessClass::Other => {
                other_count += 1;
                let label = p.exe_name.clone().unwrap_or_else(|| p.comm.clone());
                *other_groups.entry(label).or_default() += 1;
            }
            ProcessClass::Exempt => exempt_count += 1,
        }
    }

    println!();
    println!(
        "Processes      : {vip_count} FG/VIP, {drm_count} BG-DRM (LP-E nice 0), {other_count} BG (LP-E pinned in balanced/eco), {exempt_count} Exempt"
    );
    if !vip_groups.is_empty() {
        let list: Vec<String> = vip_groups
            .iter()
            .map(|(k, v)| {
                if *v > 1 {
                    format!("{k}({v})")
                } else {
                    k.clone()
                }
            })
            .collect();
        println!("Boosted apps   : {}", list.join(", "));
    }
    if !other_groups.is_empty() {
        let mut top: Vec<(&String, &usize)> = other_groups.iter().collect();
        top.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let list: Vec<String> = top
            .into_iter()
            .take(10)
            .map(|(k, v)| {
                if *v > 1 {
                    format!("{k}({v})")
                } else {
                    k.clone()
                }
            })
            .collect();
        println!("Top BG apps    : {}", list.join(", "));
    }
}

fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let pos = json.find(&pat)? + pat.len();
    let rest = &json[pos..];
    let digits: String = rest
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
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

fn extract_json_string_array(json: &str, key: &str) -> Option<Vec<String>> {
    let pat = format!("\"{key}\":[");
    let start = json.find(&pat)? + pat.len();
    let rest = &json[start..];
    let end = rest.find(']')?;
    let inner = rest[..end].trim();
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

fn run_check(config_path: &str) {
    let cfg = load_config(config_path);
    let mut ov = RuntimeOverlays {
        persisted: load_overrides(config_path),
        uptime_ticks: linux::read_uptime_ticks(),
        ..Default::default()
    };
    let procs = linux::scan_processes();
    if let Ok(live_info) = linux::send_control_command("STATUS") {
        ov.boosted_pids = parse_boosts(&live_info)
            .into_iter()
            .map(|(pid, _)| pid)
            .collect();
        let active_vt = extract_json_string(&live_info, "active_vt").or_else(linux::read_active_vt);
        let vt_focus = live_info.contains("\"vt_focus\":true");
        let focus_active = live_info.contains("\"focus_active\":true");
        if !vt_focus
            && focus_active
            && let Some(vt) = active_vt.clone()
        {
            ov.focus_bridge_vts.insert(vt);
        }
        let sess = active_vt.as_deref().and_then(linux::find_vt_session);
        ov.update_active_vt_state(active_vt, sess, &cfg);
        if focus_active {
            ov.focus_active = true;
            if let Some(tokens) = extract_json_string_array(&live_info, "vip_patterns") {
                ov.current_focus = Some(FocusTarget { pid: None, tokens });
            }
            if policy::is_focused_terminal(&ov) {
                let eligible = policy::eligible_terminal_pty_minors(&procs);
                let empty = std::collections::HashSet::new();
                ov.active_pty_minors = linux::resolve_active_pty_minors(&empty, &eligible);
            }
        }
    } else {
        let active_vt = linux::read_active_vt();
        let sess = active_vt.as_deref().and_then(linux::find_vt_session);
        ov.update_active_vt_state(active_vt, sess, &cfg);
    }
    let topo = linux::detect_topology();
    ov.drm_client_pids = linux::scan_drm_client_pids(&procs);
    let classes = classify_processes(&procs, &cfg, &ov);

    let mut out = io::BufWriter::new(io::stdout().lock());
    if writeln!(
        out,
        "{:<8} {:<7} {:<18} {:<18} {:<10} {}",
        "PID", "CLASS", "COMM", "EXE", "CPUS", "UCLAMP"
    )
    .is_err()
    {
        return;
    }
    for p in &procs {
        let cls = classes.get(&p.pid).copied().unwrap_or(ProcessClass::Exempt);
        if cls == ProcessClass::Exempt {
            continue;
        }
        let cls_str = match cls {
            ProcessClass::Vip => "VIP",
            ProcessClass::BackgroundDrm => "DRM",
            ProcessClass::Other => "BG",
            ProcessClass::Exempt => "EXEMPT",
        };
        let exe = p.exe_name.as_deref().unwrap_or("-");
        let cpus = linux::get_thread_affinity(p.pid, &topo.all_cpus)
            .map(|v| format_cpu_list(&v))
            .unwrap_or_else(|| "?".into());
        let uclamp = linux::get_thread_sched_attr(p.pid)
            .map(|a| format!("{}..{}", a.sched_util_min, a.sched_util_max))
            .unwrap_or_else(|| "?".into());
        if writeln!(
            out,
            "{:<8} {:<7} {:<18} {:<18} {:<10} {}",
            p.pid, cls_str, p.comm, exe, cpus, uclamp
        )
        .is_err()
        {
            return;
        }
    }
    let _ = out.flush();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AppliedPidStamp {
    starttime: u64,
    num_threads: u32,
    class: ProcessClass,
    profile: PowerProfile,
    on_ac: bool,
    idle_quiet: bool,
    bg_pool: CpuPool,
}

struct DaemonCtx {
    proc_cache: ProcScanCache,
    applied_pids: HashMap<i32, AppliedPidStamp>,
    last_focus_ticks: HashMap<(i32, u64), u64>,
    last_focus_ticks_ts: Option<Instant>,
    last_focused_cpu_pct: f64,
    state: PolicyState,
    energy: EnergyTracker,
    last_effective: Option<PowerProfile>,
    last_idle_quiet: bool,
    last_full_sweep: Instant,
    last_reconcile: Instant,
    /// Set while a terminal is focused and active.
    terminal_watch: Option<policy::TerminalWatch>,
    last_energy_ts: u64,
    last_history_save: Instant,
    manual_fan_override: bool,
    platform_profile_restore: Option<(String, PowerProfile, bool)>,
    power_limit: power_limit::PackagePowerLimit,
    last_cpu_stat: HashMap<usize, (u64, u64)>,
    last_cpu_stat_ts: Option<Instant>,
    last_cpu_busy: HashMap<usize, u8>,
    last_rapl_pkg_uj: Option<u64>,
    last_rapl_pkg_max_uj: Option<u64>,
    last_rapl_ts: Option<Instant>,
    last_pkg_now_mw: u64,
    telemetry: TelemetryHistory,
    last_p_apps: Vec<String>,
    last_e_apps: Vec<String>,
    orphaned_hold: OrphanedHoldTracker,
    pp_hotkey: policy::PlatformProfileHotkeyTracker,
    last_base_profile: PowerProfile,
    drain_platform_profile: bool,
    last_drift_fix: Option<Instant>,
    cgroup_steering: cgroup::CgroupSteering,
    background_reclaim: reclaim::BackgroundReclaim,
    kbd_eco: policy::KbdBacklightEcoTracker,
}

fn refresh_active_vt(overlays: &mut RuntimeOverlays, cfg: &Config) {
    let active_vt = linux::read_active_vt();
    let session = active_vt.as_deref().and_then(linux::find_vt_session);
    overlays.update_active_vt_state(active_vt, session, cfg);
}

fn run_daemon(config_path: &str) {
    let mut cfg = load_config(config_path);
    let mut overlays = RuntimeOverlays {
        persisted: load_overrides(config_path),
        ..Default::default()
    };
    refresh_active_vt(&mut overlays, &cfg);
    let topo = linux::detect_topology();

    let listener = match linux::bind_control_socket() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("lapmode: fatal socket error: {e}");
            process::exit(1);
        }
    };

    let mut input_monitor = InputIdleMonitor::new(Duration::from_secs(cfg.input_idle_secs));
    let perf_vts_label = if cfg.performance_vts.is_empty() {
        "none".to_string()
    } else {
        cfg.performance_vts.join(",")
    };

    let mut watcher = match EventWatcher::new("/etc/tuned", "/dev/input", listener.as_raw_fd()) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("lapmode: fatal watcher init error: {e}");
            process::exit(1);
        }
    };

    eprintln!(
        "lapmode: starting (hybrid={}, P={}, E={}, input_devs={}, app_slices={}, idle={}s, perf_vts={}, pp_hotkey={}, mode_key_events={}, config={}, sock={})",
        topo.is_hybrid,
        format_cpu_list(&topo.perf_cpus),
        format_cpu_list(&topo.eff_cpus),
        input_monitor.device_count(),
        watcher.app_slice_watch_count(),
        cfg.input_idle_secs,
        perf_vts_label,
        cfg.platform_profile_hotkey.as_str(),
        watcher.has_mode_key_events(),
        config_path,
        linux::SOCKET_PATH
    );

    let mut energy = EnergyTracker::default();
    if let Ok(raw_hist) = fs::read_to_string(ENERGY_HISTORY_PATH) {
        energy.load_history(&raw_hist);
    }

    let (init_base, _) = linux::read_active_profile();
    let init_pp = linux::read_platform_profile();
    let init_on_ac = linux::is_on_ac_power();

    let mut ctx = DaemonCtx {
        proc_cache: ProcScanCache::default(),
        applied_pids: HashMap::with_capacity(512),
        last_focus_ticks: HashMap::with_capacity(256),
        last_focus_ticks_ts: None,
        last_focused_cpu_pct: 0.0,
        state: PolicyState::default(),
        energy,
        last_effective: None,
        last_idle_quiet: false,
        last_full_sweep: Instant::now(),
        last_reconcile: Instant::now(),
        terminal_watch: None,
        last_energy_ts: 0,
        last_history_save: Instant::now(),
        manual_fan_override: false,
        platform_profile_restore: None,
        power_limit: power_limit::PackagePowerLimit::new(),
        last_cpu_stat: linux::read_per_cpu_stat(),
        last_cpu_stat_ts: Some(Instant::now()),
        last_cpu_busy: HashMap::new(),
        last_rapl_pkg_uj: None,
        last_rapl_pkg_max_uj: None,
        last_rapl_ts: None,
        last_pkg_now_mw: 0,
        telemetry: TelemetryHistory::default(),
        last_p_apps: Vec::new(),
        last_e_apps: Vec::new(),
        orphaned_hold: OrphanedHoldTracker::default(),
        pp_hotkey: policy::PlatformProfileHotkeyTracker::new(init_pp, init_on_ac),
        last_base_profile: init_base,
        drain_platform_profile: false,
        last_drift_fix: None,
        cgroup_steering: cgroup::CgroupSteering::load(),
        background_reclaim: reclaim::BackgroundReclaim::start(),
        kbd_eco: policy::KbdBacklightEcoTracker::default(),
    };
    let mut settle_deadline: Option<Instant> = None;
    let mut launch_settle = policy::LaunchSettleSchedule::default();

    reconcile_once(&cfg, &mut overlays, &topo, &mut ctx, true);

    loop {
        let now = Instant::now();
        if let Some(became_idle) = input_monitor.tick(now) {
            overlays.set_input_idle(became_idle);
            reconcile_once(&cfg, &mut overlays, &topo, &mut ctx, false);
        }

        let now = Instant::now();
        let next_due = [
            settle_deadline,
            launch_settle.next_deadline(),
            overlays.next_deadline(),
            input_monitor.next_deadline(),
            ctx.orphaned_hold.next_deadline(),
            ctx.pp_hotkey.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min();

        // While a terminal is focused, look every 1.5s whether the active tab or its command
        // changed. Only a change or the regular poll interval costs a full /proc scan.
        let base_poll_ms = if ctx.terminal_watch.is_some() {
            let until_poll = Duration::from_millis(cfg.poll_interval_ms)
                .saturating_sub(now.duration_since(ctx.last_reconcile));
            (until_poll.as_micros().div_ceil(1000) as u64).min(TERMINAL_CHECK_MS)
        } else {
            cfg.poll_interval_ms
        };
        let timeout_ms = if let Some(deadline) = next_due {
            if now >= deadline {
                0
            } else {
                deadline
                    .duration_since(now)
                    .as_micros()
                    .div_ceil(1000)
                    .min(base_poll_ms as u128) as i32
            }
        } else {
            base_poll_ms.min(i32::MAX as u64) as i32
        };

        if std::mem::take(&mut ctx.drain_platform_profile) {
            watcher.drain_platform_profile();
        }
        let armed_fds = input_monitor.armed_fds();
        let event = watcher.wait(timeout_ms, &armed_fds);
        let mut is_terminate = false;
        let is_timeout = matches!(event, WakeEvent::Timeout);
        match event {
            WakeEvent::TerminateSignal => {
                is_terminate = true;
                eprintln!(
                    "lapmode: shutting down, restoring {} modified threads",
                    ctx.state.tracked_count()
                );
                save_energy_history(&ctx.energy);
                if ctx.manual_fan_override {
                    let _ = linux::set_dual_fan_levels("auto", "auto");
                }
                if ctx.kbd_eco.is_active() {
                    let cur_kbd = linux::read_kbd_backlights();
                    for (name, val) in ctx.kbd_eco.restore_on_shutdown(&cur_kbd) {
                        let _ = linux::write_kbd_backlight(&name, val);
                    }
                }
                if let Some((saved_pp, saved_base, saved_on_ac)) =
                    ctx.platform_profile_restore.take()
                {
                    let (base_profile, _) = linux::read_active_profile();
                    let on_ac = linux::is_on_ac_power();
                    let choices = linux::read_platform_profile_choices();
                    if let Some(restore_pp) = policy::resolve_platform_profile_restore(
                        base_profile,
                        on_ac,
                        &saved_pp,
                        saved_base,
                        saved_on_ac,
                        &choices,
                    ) {
                        let _ = linux::write_platform_profile(&restore_pp);
                    }
                }
                ctx.power_limit.apply(0);
                ctx.background_reclaim.stop();
                ctx.cgroup_steering.restore_all();
                restore_all(&mut ctx.state, &topo);
                let _ = fs::remove_file(linux::SOCKET_PATH);
            }
            WakeEvent::ReloadSignal => {
                eprintln!("lapmode: reloading config from {config_path}");
                cfg = load_config(config_path);
                overlays.persisted = load_overrides(config_path);
                refresh_active_vt(&mut overlays, &cfg);
                watcher.refresh_app_slice_watches();
                if cfg.startup_boost_secs == 0 {
                    launch_settle.clear();
                }
                input_monitor.set_idle_timeout(Duration::from_secs(cfg.input_idle_secs));
                if cfg.input_idle_secs == 0 {
                    overlays.set_input_idle(false);
                }
                ctx.applied_pids.clear();
                reconcile_once(&cfg, &mut overlays, &topo, &mut ctx, true);
            }
            WakeEvent::VtChanged => {
                refresh_active_vt(&mut overlays, &cfg);
                watcher.refresh_app_slice_watches();
                input_monitor.note_external_activity(Instant::now());
                overlays.set_input_idle(false);
                reconcile_once(&cfg, &mut overlays, &topo, &mut ctx, false);
            }
            WakeEvent::SocketReady => {
                while let Ok((stream, _)) = listener.accept() {
                    handle_client(
                        stream,
                        config_path,
                        &cfg,
                        &mut overlays,
                        &topo,
                        &mut ctx,
                        &mut input_monitor,
                    );
                }
                if watcher.app_slice_watch_count() == 0 {
                    watcher.refresh_app_slice_watches();
                }
            }
            WakeEvent::InputActivity => {
                if input_monitor.on_input_ready(Instant::now()) {
                    overlays.set_input_idle(false);
                    reconcile_once(&cfg, &mut overlays, &topo, &mut ctx, false);
                }
            }
            WakeEvent::InputDevicesChanged => {
                input_monitor.refresh_devices();
            }
            WakeEvent::AppLaunch => {
                if cfg.startup_boost_secs > 0 && overlays.is_focus_boost_active() {
                    reconcile_once(&cfg, &mut overlays, &topo, &mut ctx, false);
                    launch_settle.trigger(Instant::now());
                }
            }
            WakeEvent::ProfileFileChanged => {
                let (new_base, _) = linux::read_active_profile();
                let on_ac = linux::is_on_ac_power();
                let choices = linux::read_platform_profile_choices();
                ctx.pp_hotkey
                    .note_ppd_switch(new_base, on_ac, &choices, Instant::now());
                reconcile_once(&cfg, &mut overlays, &topo, &mut ctx, false);
                settle_deadline = Some(Instant::now() + Duration::from_millis(450));
            }
            WakeEvent::PlatformProfileChanged => {
                let now = Instant::now();
                let cur_pp = linux::read_platform_profile();
                let on_ac = linux::is_on_ac_power();
                let lid_closed = linux::is_lid_closed();
                // With real key events available, a sysfs change is never treated as a key press.
                if watcher.has_mode_key_events() || overlays.vt_performance_active || lid_closed {
                    ctx.pp_hotkey
                        .note_ignored_observation(cur_pp.as_deref(), on_ac, now);
                } else {
                    let (cur_base, _) = linux::read_active_profile();
                    let _ = ctx.pp_hotkey.on_platform_profile_event(
                        cfg.platform_profile_hotkey,
                        cur_pp.as_deref(),
                        on_ac,
                        lid_closed,
                        cur_base,
                        ctx.last_base_profile,
                        overlays.turbo_remaining_secs(now) > 0,
                        now,
                    );
                }
            }
            WakeEvent::ModeKeyPressed => {
                let now = Instant::now();
                let cur_pp = linux::read_platform_profile();
                let (cur_base, _) = linux::read_active_profile();
                if !overlays.vt_performance_active
                    && let Some(target) = ctx.pp_hotkey.on_mode_key(
                        cfg.platform_profile_hotkey,
                        cur_pp.as_deref(),
                        cur_base,
                        overlays.turbo_remaining_secs(now) > 0,
                        now,
                    )
                {
                    eprintln!("lapmode: mode key pressed -> {}", target.as_str());
                    apply_hotkey_target(
                        target,
                        &cfg,
                        &mut overlays,
                        &topo,
                        &mut ctx,
                        &mut settle_deadline,
                    );
                }
            }
            WakeEvent::Ignored => {}
            WakeEvent::Timeout => {
                let hotkey_committed = commit_pending_hotkey(
                    &cfg,
                    &mut overlays,
                    &topo,
                    &mut ctx,
                    &mut settle_deadline,
                );
                let now = Instant::now();
                if let Some(deadline) = settle_deadline
                    && now >= deadline
                {
                    settle_deadline = None;
                }
                let _ = launch_settle.consume_due(now);
                if let Some(became_idle) = input_monitor.tick(now) {
                    overlays.set_input_idle(became_idle);
                }
                let periodic_full =
                    now.duration_since(ctx.last_full_sweep) >= Duration::from_secs(60);
                if periodic_full || watcher.app_slice_watch_count() == 0 {
                    watcher.refresh_app_slice_watches();
                }
                let poll_due = now.duration_since(ctx.last_reconcile)
                    >= Duration::from_millis(cfg.poll_interval_ms);
                let timer_due = next_due.is_some_and(|d| now >= d);
                if !periodic_full
                    && !poll_due
                    && !timer_due
                    && let Some(watch) = &ctx.terminal_watch
                    && !linux::terminal_changed(watch)
                {
                    continue;
                }
                if !hotkey_committed || periodic_full {
                    reconcile_once(&cfg, &mut overlays, &topo, &mut ctx, periodic_full);
                }
            }
        }
        if is_terminate {
            break;
        }
        if !is_timeout
            && ctx
                .pp_hotkey
                .next_deadline()
                .is_some_and(|d| Instant::now() >= d)
        {
            let _ = commit_pending_hotkey(
                &cfg,
                &mut overlays,
                &topo,
                &mut ctx,
                &mut settle_deadline,
            );
        }
    }
}

fn commit_pending_hotkey(
    cfg: &Config,
    overlays: &mut RuntimeOverlays,
    topo: &CpuTopology,
    ctx: &mut DaemonCtx,
    settle_deadline: &mut Option<Instant>,
) -> bool {
    if !ctx
        .pp_hotkey
        .next_deadline()
        .is_some_and(|d| Instant::now() >= d)
    {
        return false;
    }
    let now = Instant::now();
    let cur_pp = linux::read_platform_profile();
    let on_ac = linux::is_on_ac_power();
    let lid_closed = linux::is_lid_closed();
    if overlays.vt_performance_active {
        ctx.pp_hotkey
            .note_ignored_observation(cur_pp.as_deref(), on_ac, now);
        return false;
    }
    let (cur_base, _) = linux::read_active_profile();
    let Some((pp_str, target)) = ctx.pp_hotkey.poll_pending(
        cfg.platform_profile_hotkey,
        cur_pp.as_deref(),
        on_ac,
        lid_closed,
        cur_base,
        ctx.last_base_profile,
        overlays.turbo_remaining_secs(now) > 0,
        now,
    ) else {
        return false;
    };
    if let Some(holds) = linux::read_ppd_holds()
        && policy::ppd_hold_transition_in_flight(cur_base, &holds)
    {
        eprintln!(
            "lapmode: ignoring platform_profile={pp_str} while PPD hold transition is in flight"
        );
        return false;
    }
    eprintln!(
        "lapmode: hardware mode hotkey (platform_profile={pp_str}) -> {}",
        target.as_str()
    );
    apply_hotkey_target(target, cfg, overlays, topo, ctx, settle_deadline)
}

fn apply_hotkey_target(
    target: PowerProfile,
    cfg: &Config,
    overlays: &mut RuntimeOverlays,
    topo: &CpuTopology,
    ctx: &mut DaemonCtx,
    settle_deadline: &mut Option<Instant>,
) -> bool {
    let now = Instant::now();
    let on_ac = linux::is_on_ac_power();
    if target != PowerProfile::Performance {
        overlays.set_turbo_seconds(now, 0);
    }
    overlays.clear_tuning_overrides();
    let choices = linux::read_platform_profile_choices();
    ctx.pp_hotkey.note_ppd_switch(target, on_ac, &choices, now);
    match linux::set_ppd_profile(target) {
        Ok(()) => {
            ctx.last_base_profile = target;
            reconcile_once(cfg, overlays, topo, ctx, false);
            *settle_deadline = Some(Instant::now() + Duration::from_millis(450));
            true
        }
        Err(e) => {
            eprintln!("lapmode: hardware mode hotkey failed to switch profile: {e}");
            false
        }
    }
}

fn handle_client(
    mut stream: UnixStream,
    config_path: &str,
    cfg: &Config,
    overlays: &mut RuntimeOverlays,
    topo: &CpuTopology,
    ctx: &mut DaemonCtx,
    input_monitor: &mut InputIdleMonitor,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let Some(peer) = linux::get_peer_cred(&stream) else {
        let _ = writeln!(stream, "ERR peer_cred");
        return;
    };

    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
        if reader.read_line(&mut line).is_err() {
            return;
        }
    }
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.is_empty() {
        return;
    }

    let now = Instant::now();
    match parts[0] {
        "STATUS" => {
            let (base, _) = linux::read_active_profile();
            let eff = overlays.effective_profile_for(
                base,
                linux::is_on_ac_power(),
                linux::is_lid_closed(),
                now,
            );
            let vip_list = overlays.effective_vip_patterns(cfg);
            let vip_json: Vec<String> = vip_list
                .iter()
                .map(|s| format!("\"{}\"", json_escape(s)))
                .collect();
            let always_list = overlays.always_vip_patterns(cfg);
            let always_json: Vec<String> = always_list
                .iter()
                .map(|s| format!("\"{}\"", json_escape(s)))
                .collect();
            let focused_json = match overlays.focus_label() {
                Some(lbl) => format!("\"{}\"", json_escape(&lbl)),
                None => "null".to_string(),
            };
            let active_vt_json = match overlays.active_vt.as_deref() {
                Some(vt) => format!("\"{}\"", json_escape(vt)),
                None => "null".to_string(),
            };
            let (avg5_w, avg5_pkg_w, _, _, _) = ctx.energy.avg_5m_watts();
            let avg5_mw = (avg5_w * 1000.0).round().max(0.0) as u64;
            let pkg_mw = (avg5_pkg_w * 1000.0).round().max(0.0) as u64;
            // Live instantaneous RAPL package power (used on AC hold when BAT0/power_now == 0)
            if ctx
                .last_rapl_ts
                .is_none_or(|ts| now.duration_since(ts) >= Duration::from_millis(400))
            {
                let rapl = linux::read_rapl_sample();
                if let (Some(prev_ts), Some(cur_uj)) = (ctx.last_rapl_ts, rapl.package_uj) {
                    let dt = now.duration_since(prev_ts).as_secs_f64();
                    if dt >= 0.3 && dt <= 60.0 {
                        let d_uj = rapl_delta_uj(
                            ctx.last_rapl_pkg_uj,
                            Some(cur_uj),
                            rapl.package_max_uj.or(ctx.last_rapl_pkg_max_uj),
                        );
                        if d_uj > 0 {
                            // uJ / s = uW -> / 1000 = mW
                            ctx.last_pkg_now_mw = ((d_uj as f64 / dt) / 1000.0).round() as u64;
                        }
                    }
                }
                if rapl.package_uj.is_some() {
                    ctx.last_rapl_pkg_uj = rapl.package_uj;
                    ctx.last_rapl_pkg_max_uj = rapl.package_max_uj;
                    ctx.last_rapl_ts = Some(now);
                }
            }
            let pkg_now_mw = if ctx.last_pkg_now_mw > 0 {
                ctx.last_pkg_now_mw
            } else {
                pkg_mw
            };
            let bat = linux::read_battery_sample();
            let bat_st = bat.status.unwrap_or(BatteryStatus::Unknown);
            let bat_now_mw = bat.power_now_uw / 1000;
            let now_w = bat.power_now_uw as f64 / 1_000_000.0;
            let energy_now_wh = bat.energy_now_uwh as f64 / 1_000_000.0;
            let energy_full_wh = bat.energy_full_uwh as f64 / 1_000_000.0;
            let bat_eta_secs: u64 = match bat_st {
                BatteryStatus::Discharging => {
                    let est_w = if avg5_w > 0.2 { avg5_w } else { now_w };
                    if est_w > 0.2 {
                        ((energy_now_wh / est_w) * 3600.0).round().max(0.0) as u64
                    } else {
                        0
                    }
                }
                BatteryStatus::Charging => {
                    if now_w > 0.5 && energy_full_wh > energy_now_wh {
                        (((energy_full_wh - energy_now_wh) / now_w) * 3600.0)
                            .round()
                            .max(0.0) as u64
                    } else {
                        0
                    }
                }
                _ => 0,
            };
            let therm = linux::read_thermal_snapshot();
            let pkg_temp_c = therm.pkg_temp_c.map(|c| c.round() as i64).unwrap_or(0);
            let skin_temp_c = therm.skin_temp_c.map(|c| c.round() as i64).unwrap_or(0);
            let wifi_temp_c = therm.wifi_temp_c.map(|c| c.round() as i64).unwrap_or(0);
            let fan_rpm = therm.fan_rpms.iter().copied().max().unwrap_or(0);
            let fan_rpms_json: Vec<String> = therm.fan_rpms.iter().map(|r| r.to_string()).collect();
            let fan_level_json = match &therm.fan_level {
                Some(l) => format!("\"{}\"", json_escape(l)),
                None => "null".to_string(),
            };
            let fan1_level_json = match &therm.fan1_level {
                Some(l) => format!("\"{}\"", json_escape(l)),
                None => "null".to_string(),
            };
            let fan2_level_json = match &therm.fan2_level {
                Some(l) => format!("\"{}\"", json_escape(l)),
                None => "null".to_string(),
            };
            let no_turbo = linux::read_no_turbo().unwrap_or(false);

            // Refresh per-CPU C0 busy% (at most once per 400ms to keep samples smooth)
            if ctx
                .last_cpu_stat_ts
                .is_none_or(|ts| now.duration_since(ts) >= Duration::from_millis(400))
            {
                let cur_stat = linux::read_per_cpu_stat();
                for (&cid, &(t2, i2)) in &cur_stat {
                    if let Some(&(t1, i1)) = ctx.last_cpu_stat.get(&cid) {
                        let dt = t2.saturating_sub(t1);
                        let di = i2.saturating_sub(i1);
                        let pct = if dt > 0 {
                            ((dt.saturating_sub(di) as f64 / dt as f64) * 100.0)
                                .round()
                                .clamp(0.0, 100.0) as u8
                        } else {
                            0
                        };
                        ctx.last_cpu_busy.insert(cid, pct);
                    }
                }
                ctx.last_cpu_stat = cur_stat;
                ctx.last_cpu_stat_ts = Some(now);
            }
            let cpu_rt = linux::read_cpu_runtime_status(topo);
            let cpus_json: Vec<String> = cpu_rt
                .iter()
                .map(|c| {
                    let kind = if topo.is_hybrid && topo.eff_cpus.contains(&c.id) {
                        "E"
                    } else {
                        "P"
                    };
                    let busy = ctx.last_cpu_busy.get(&c.id).copied().unwrap_or(0);
                    let mhz = c.cur_freq_khz.unwrap_or(0) / 1000;
                    let max_mhz = c.max_freq_khz.unwrap_or(0) / 1000;
                    format!(
                        "{{\"id\":{},\"kind\":\"{}\",\"busy\":{},\"mhz\":{},\"max\":{}}}",
                        c.id, kind, busy, mhz, max_mhz
                    )
                })
                .collect();
            let p_apps_json: Vec<String> = ctx
                .last_p_apps
                .iter()
                .map(|s| format!("\"{}\"", json_escape(s)))
                .collect();
            let e_apps_json: Vec<String> = ctx
                .last_e_apps
                .iter()
                .map(|s| format!("\"{}\"", json_escape(s)))
                .collect();

            let on_ac = linux::is_on_ac_power();
            let charger_max_mw = linux::read_charger_max_mw(on_ac).unwrap_or(0);
            let bat_graph_w = (now_w > 0.1).then_some(now_w);
            let pkg_graph_w = (pkg_now_mw > 50).then_some(pkg_now_mw as f64 / 1000.0);
            ctx.telemetry.push(
                linux::unix_now_secs(),
                bat_graph_w,
                pkg_graph_w,
                therm.pkg_temp_c,
                therm.skin_temp_c,
            );
            let hist = ctx.telemetry.snapshot();
            let using_pkg_w = now_w <= 0.1 && pkg_now_mw > 50;
            let compat_power_hist = if using_pkg_w && !hist.pkg_power_dw.is_empty() {
                &hist.pkg_power_dw
            } else if !using_pkg_w && !hist.bat_power_dw.is_empty() {
                &hist.bat_power_dw
            } else if !hist.bat_power_dw.is_empty() {
                &hist.bat_power_dw
            } else {
                &hist.pkg_power_dw
            };
            let join_u16 = |v: &[u16]| -> String {
                v.iter()
                    .map(|x| x.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let idle_quiet = ctx.last_idle_quiet
                && overlays.user_input_idle
                && !overlays.idle_media_keep
                && overlays.boosted_pids.is_empty()
                && eff != PowerProfile::Performance;
            let bg_pool = overlays.effective_other_cpus(eff, on_ac, idle_quiet, cfg);
            let bg_cpus = format_cpu_list(topo.cpus_for_pool(bg_pool));
            let lpe_max_mhz = overlays.effective_lpe_max_mhz(eff, on_ac, idle_quiet, cfg);
            let base_settings = cfg.profile_settings_for(base, on_ac);
            let target_refresh_hz = base_settings.display_refresh_hz;
            let kbd_backlight_off = base_settings.kbd_backlight_off;
            let has_override = overlays.bg_pool_override.is_some()
                || overlays.lpe_max_mhz_override.is_some()
                || overlays.turbo_override.is_some();
            let boosts_json: Vec<String> = overlays
                .boost_entries(now)
                .iter()
                .map(|s| format!("\"{s}\""))
                .collect();
            let resp = format!(
                "{{\"base_profile\":\"{}\",\"effective_profile\":\"{}\",\"on_ac\":{},\"no_turbo\":{},\"target_refresh_hz\":{},\"kbd_backlight_off\":{},\"active_vt\":{},\"vt_focus\":{},\"vt_performance\":{},\"focus_active\":{},\"input_idle\":{},\"idle_media_keep\":{},\"idle_quiet\":{},\"focused\":{},\"avg5_mw\":{},\"pkg_mw\":{},\"pkg_now_mw\":{},\"bat_present\":{},\"bat_pct\":{},\"bat_status\":\"{}\",\"bat_now_mw\":{},\"bat_eta_secs\":{},\"charger_max_mw\":{},\"pkg_temp_c\":{},\"skin_temp_c\":{},\"wifi_temp_c\":{},\"fan_rpm\":{},\"fan_rpms\":[{}],\"fan_level\":{},\"fan1_level\":{},\"fan2_level\":{},\"dual_fan\":{},\"fan_ctrl\":{},\"bg_pool\":\"{}\",\"bg_cpus\":\"{}\",\"lpe_max_mhz\":{},\"has_override\":{},\"turbo_remaining_secs\":{},\"full_leases\":{},\"boosted_pids\":{},\"boosts\":[{}],\"hist_step_secs\":{},\"hist_power_dw\":[{}],\"hist_bat_dw\":[{}],\"hist_pkg_dw\":[{}],\"hist_pkg_c\":[{}],\"hist_skin_c\":[{}],\"cpus\":[{}],\"p_apps\":[{}],\"e_apps\":[{}],\"always_vip\":[{}],\"vip_patterns\":[{}]}}",
                base.as_str(),
                eff.as_str(),
                on_ac,
                no_turbo,
                target_refresh_hz,
                kbd_backlight_off,
                active_vt_json,
                overlays.is_vt_focus_active(),
                overlays.vt_performance_active,
                overlays.focus_active,
                overlays.user_input_idle,
                overlays.idle_media_keep,
                idle_quiet,
                focused_json,
                avg5_mw,
                pkg_mw,
                pkg_now_mw,
                bat.present,
                bat.capacity_pct,
                bat_st.as_str(),
                bat_now_mw,
                bat_eta_secs,
                charger_max_mw,
                pkg_temp_c,
                skin_temp_c,
                wifi_temp_c,
                fan_rpm,
                fan_rpms_json.join(","),
                fan_level_json,
                fan1_level_json,
                fan2_level_json,
                therm.dual_fan_available,
                therm.fan_control_enabled,
                bg_pool.as_str(),
                json_escape(&bg_cpus),
                lpe_max_mhz,
                has_override,
                overlays.turbo_remaining_secs(now),
                overlays.full_lease_pids.len(),
                overlays.boosted_pids.len(),
                boosts_json.join(","),
                ctx.telemetry.bucket_secs(),
                join_u16(compat_power_hist),
                join_u16(&hist.bat_power_dw),
                join_u16(&hist.pkg_power_dw),
                join_u16(&hist.pkg_c),
                join_u16(&hist.skin_c),
                cpus_json.join(","),
                p_apps_json.join(","),
                e_apps_json.join(","),
                always_json.join(","),
                vip_json.join(","),
            );
            let _ = writeln!(stream, "{resp}");
        }
        "INPUT" => {
            let state_str = parts.get(1).copied().unwrap_or("ACTIVE");
            let idle = state_str.eq_ignore_ascii_case("IDLE");
            // Ignore INPUT IDLE/ACTIVE from a compositor sitting on an inactive background VT
            // (for example GNOME Shell on tty2 timing out while the user is active on tty3/tty10).
            let peer_vt = linux::resolve_peer_vt(peer.pid, peer.uid);
            if peer_vt.is_some() && overlays.active_vt.is_some() && peer_vt != overlays.active_vt {
                let _ = writeln!(stream, "OK");
                return;
            }
            if cfg.input_idle_secs == 0 {
                if overlays.user_input_idle {
                    input_monitor.note_external_activity(now);
                    overlays.set_input_idle(false);
                    reconcile_once(cfg, overlays, topo, ctx, false);
                }
                let _ = writeln!(stream, "OK");
                return;
            }
            let effective_idle = policy::resolve_external_input_idle(idle, cfg.input_idle_secs);
            if effective_idle {
                input_monitor.note_external_idle();
            } else {
                input_monitor.note_external_activity(now);
            }
            overlays.set_input_idle(effective_idle);
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK");
        }
        "ENERGY" => {
            let report = ctx.energy.format_report(linux::unix_now_secs());
            let _ = stream.write_all(report.as_bytes());
        }
        "FOCUS" => {
            let raw_pid = parts
                .get(1)
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0);
            let pid = if raw_pid > 2 && linux::peer_owns_pid(peer.uid, raw_pid) {
                Some(raw_pid)
            } else {
                None
            };
            let mut tokens = Vec::new();
            for raw_tok in parts.iter().skip(2).take(8) {
                if let Ok(norm) = normalize_vip_pattern(raw_tok) {
                    tokens.push(norm);
                }
            }
            let target = FocusTarget { pid, tokens };
            let peer_vt =
                linux::resolve_peer_vt(peer.pid, peer.uid).or_else(|| overlays.active_vt.clone());
            let from_background_vt =
                peer_vt.is_some() && overlays.active_vt.is_some() && peer_vt != overlays.active_vt;
            overlays.register_focus_bridge_vt(peer_vt, cfg);
            let prev_idle = overlays.user_input_idle;
            let prev_media = overlays.idle_media_keep;
            overlays.set_focus(target, now, Duration::from_millis(cfg.focus_grace_ms));
            if from_background_vt {
                overlays.user_input_idle = prev_idle;
                overlays.idle_media_keep = prev_media;
            } else {
                input_monitor.note_external_activity(now);
            }
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK");
        }
        "ACTIVATE" => {
            let raw_pid = parts
                .get(1)
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0);
            let pid = if raw_pid > 2 && linux::peer_owns_pid(peer.uid, raw_pid) {
                Some(raw_pid)
            } else {
                None
            };
            let mut tokens = Vec::new();
            for raw_tok in parts.iter().skip(2).take(8) {
                if let Ok(norm) = normalize_vip_pattern(raw_tok) {
                    tokens.push(norm);
                }
            }
            let target = FocusTarget { pid, tokens };
            let peer_vt =
                linux::resolve_peer_vt(peer.pid, peer.uid).or_else(|| overlays.active_vt.clone());
            let from_background_vt =
                peer_vt.is_some() && overlays.active_vt.is_some() && peer_vt != overlays.active_vt;
            if !from_background_vt {
                overlays.set_activation_boost(
                    target,
                    now,
                    Duration::from_secs(policy::ACTIVATION_BOOST_SECS),
                );
                input_monitor.note_external_activity(now);
                reconcile_once(cfg, overlays, topo, ctx, false);
            }
            let _ = writeln!(stream, "OK");
        }
        "BOOST_PID" => {
            let Some(pid) = parts.get(1).and_then(|s| s.parse::<i32>().ok()) else {
                let _ = writeln!(stream, "ERR bad_pid");
                return;
            };
            if !linux::peer_owns_pid(peer.uid, pid) {
                let _ = writeln!(stream, "ERR permission_denied");
                return;
            }
            let secs = match parts.get(2).map(|s| s.parse::<u64>()) {
                None => 0,
                Some(Ok(secs)) => secs,
                Some(Err(_)) => {
                    let _ = writeln!(stream, "ERR bad_seconds");
                    return;
                }
            };
            overlays.boost_pid(pid, now, secs);
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK");
        }
        "UNBOOST_PID" => {
            let Some(pid) = parts.get(1).and_then(|s| s.parse::<i32>().ok()) else {
                let _ = writeln!(stream, "ERR bad_pid");
                return;
            };
            if Path::new(&format!("/proc/{pid}")).exists() && !linux::peer_owns_pid(peer.uid, pid) {
                let _ = writeln!(stream, "ERR permission_denied");
                return;
            }
            overlays.unboost_pid(pid);
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK");
        }
        "FULL_LEASE" => {
            let Some(pid) = parts.get(1).and_then(|s| s.parse::<i32>().ok()) else {
                let _ = writeln!(stream, "ERR bad_pid");
                return;
            };
            if !linux::peer_owns_pid(peer.uid, pid) {
                let _ = writeln!(stream, "ERR permission_denied");
                return;
            }
            overlays.full_lease_pids.insert(pid);
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK");
        }
        "UNFULL_LEASE" => {
            let Some(pid) = parts.get(1).and_then(|s| s.parse::<i32>().ok()) else {
                let _ = writeln!(stream, "ERR bad_pid");
                return;
            };
            if Path::new(&format!("/proc/{pid}")).exists() && !linux::peer_owns_pid(peer.uid, pid) {
                let _ = writeln!(stream, "ERR permission_denied");
                return;
            }
            overlays.full_lease_pids.remove(&pid);
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK");
        }
        "VIP_ADD" => {
            let Some(raw) = parts.get(1) else {
                let _ = writeln!(stream, "ERR missing_pattern");
                return;
            };
            let persist = parts.get(2).is_some_and(|s| *s == "save");
            match normalize_vip_pattern(raw) {
                Ok(norm) => {
                    overlays.add_session_vip(norm.clone());
                    if persist {
                        let _ = overlays.persisted.add(&norm);
                        if let Err(e) = save_overrides(config_path, &overlays.persisted) {
                            reconcile_once(cfg, overlays, topo, ctx, false);
                            let _ = writeln!(stream, "ERR save_failed: {e}");
                            return;
                        }
                    }
                    reconcile_once(cfg, overlays, topo, ctx, false);
                    let _ = writeln!(stream, "OK {norm}");
                }
                Err(e) => {
                    let _ = writeln!(stream, "ERR {e}");
                }
            }
        }
        "VIP_REMOVE" => {
            let Some(raw) = parts.get(1) else {
                let _ = writeln!(stream, "ERR missing_pattern");
                return;
            };
            let persist = parts.get(2).is_some_and(|s| *s == "save");
            match normalize_vip_pattern(raw) {
                Ok(norm) => {
                    overlays.remove_session_vip(norm.clone());
                    if persist {
                        let _ = overlays.persisted.remove(&norm);
                        if let Err(e) = save_overrides(config_path, &overlays.persisted) {
                            reconcile_once(cfg, overlays, topo, ctx, false);
                            let _ = writeln!(stream, "ERR save_failed: {e}");
                            return;
                        }
                    }
                    reconcile_once(cfg, overlays, topo, ctx, false);
                    let _ = writeln!(stream, "OK {norm}");
                }
                Err(e) => {
                    let _ = writeln!(stream, "ERR {e}");
                }
            }
        }
        "TURBO" => {
            let Some(secs) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) else {
                let _ = writeln!(stream, "ERR bad_seconds");
                return;
            };
            let clamped = secs.min(3600);
            overlays.set_turbo_seconds(now, clamped);
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK {clamped}");
        }
        "TURBO_BOOST" => {
            let Some(raw) = parts.get(1) else {
                let _ = writeln!(stream, "ERR missing_state");
                return;
            };
            match raw.to_ascii_lowercase().as_str() {
                "on" | "1" | "true" => overlays.turbo_override = Some(true),
                "off" | "0" | "false" => overlays.turbo_override = Some(false),
                "default" | "reset" => overlays.turbo_override = None,
                _ => {
                    let _ = writeln!(stream, "ERR bad_state");
                    return;
                }
            }
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK {}", raw.to_ascii_lowercase());
        }
        "PROFILE" => {
            let Some(raw) = parts.get(1) else {
                let _ = writeln!(stream, "ERR missing_profile");
                return;
            };
            let target = if raw.eq_ignore_ascii_case("toggle") {
                let (cur_base, _) = linux::read_active_profile();
                policy::resolve_hotkey_target_profile(
                    PlatformProfileHotkeyMode::Toggle,
                    cur_base,
                    overlays.turbo_remaining_secs(now) > 0,
                    "",
                )
                .unwrap_or(PowerProfile::Balanced)
            } else {
                let Some(p) = PowerProfile::parse_any(raw) else {
                    let _ = writeln!(stream, "ERR bad_profile");
                    return;
                };
                p
            };
            if target != PowerProfile::Performance {
                overlays.set_turbo_seconds(now, 0);
            }
            overlays.clear_tuning_overrides();
            let on_ac = linux::is_on_ac_power();
            let choices = linux::read_platform_profile_choices();
            ctx.pp_hotkey.note_ppd_switch(target, on_ac, &choices, now);
            match linux::set_ppd_profile(target) {
                Ok(()) => {
                    ctx.last_base_profile = target;
                    reconcile_once(cfg, overlays, topo, ctx, false);
                    let _ = writeln!(stream, "OK {}", target.as_str());
                }
                Err(e) => {
                    let _ = writeln!(stream, "ERR {e}");
                }
            }
        }
        "BG_POOL" => {
            let Some(raw) = parts.get(1) else {
                let _ = writeln!(stream, "ERR missing_pool");
                return;
            };
            if raw.eq_ignore_ascii_case("default") || raw.eq_ignore_ascii_case("reset") {
                overlays.bg_pool_override = None;
                reconcile_once(cfg, overlays, topo, ctx, false);
                let _ = writeln!(stream, "OK default");
                return;
            }
            match CpuPool::parse(raw) {
                Ok(pool) => {
                    overlays.bg_pool_override = Some(pool);
                    reconcile_once(cfg, overlays, topo, ctx, false);
                    let _ = writeln!(stream, "OK {}", pool.as_str());
                }
                Err(e) => {
                    let _ = writeln!(stream, "ERR {e}");
                }
            }
        }
        "LPE_MAX" => {
            let Some(raw) = parts.get(1) else {
                let _ = writeln!(stream, "ERR missing_mhz");
                return;
            };
            if raw.eq_ignore_ascii_case("default") || raw.eq_ignore_ascii_case("reset") {
                overlays.lpe_max_mhz_override = None;
                reconcile_once(cfg, overlays, topo, ctx, false);
                let _ = writeln!(stream, "OK default");
                return;
            }
            let Ok(mhz) = raw.parse::<u64>() else {
                let _ = writeln!(stream, "ERR bad_mhz");
                return;
            };
            overlays.lpe_max_mhz_override = Some(mhz.min(6000));
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK {mhz}");
        }
        "FAN" => {
            let Some(a1) = parts.get(1).copied() else {
                let _ = writeln!(stream, "ERR missing_level");
                return;
            };
            let res = if let Some(a2) = parts.get(2).copied() {
                if a1.eq_ignore_ascii_case("f1") {
                    linux::set_single_fan_level(1, a2)
                } else if a1.eq_ignore_ascii_case("f2") {
                    linux::set_single_fan_level(2, a2)
                } else {
                    linux::set_dual_fan_levels(a1, a2)
                }
            } else {
                linux::set_dual_fan_levels(a1, a1)
            };
            match res {
                Ok(()) => {
                    let th = linux::read_thermal_snapshot();
                    let both_auto = th.fan1_level.as_deref() == Some("auto")
                        && th.fan2_level.as_deref() == Some("auto");
                    ctx.manual_fan_override = !both_auto;
                    let _ = writeln!(
                        stream,
                        "OK {}/{}",
                        th.fan1_level.as_deref().unwrap_or(a1),
                        th.fan2_level.as_deref().unwrap_or(a1)
                    );
                }
                Err(e) => {
                    let _ = writeln!(stream, "ERR {e}");
                }
            }
        }
        "RESET_TUNING" => {
            overlays.clear_tuning_overrides();
            overlays.set_turbo_seconds(now, 0);
            if ctx.manual_fan_override {
                let _ = linux::set_dual_fan_levels("auto", "auto");
                ctx.manual_fan_override = false;
            }
            reconcile_once(cfg, overlays, topo, ctx, false);
            let _ = writeln!(stream, "OK");
        }
        _ => {
            let _ = writeln!(stream, "ERR unknown_command");
        }
    }
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn reconcile_once(
    cfg: &Config,
    overlays: &mut RuntimeOverlays,
    topo: &CpuTopology,
    ctx: &mut DaemonCtx,
    full_sweep: bool,
) {
    let now = Instant::now();
    ctx.last_reconcile = now;
    // Refresh uptime_ticks before scanning so recent_floor and cold-start checks agree.
    overlays.uptime_ticks = linux::read_uptime_ticks();
    let recent_floor = (cfg.startup_boost_secs > 0)
        .then(|| {
            overlays
                .uptime_ticks
                .map(|u| u.saturating_sub(cfg.startup_boost_secs.saturating_mul(100)))
        })
        .flatten();
    let procs = ctx
        .proc_cache
        .scan_with_recent_floor(full_sweep, recent_floor);
    let live_pids: HashSet<i32> = procs.iter().map(|p| p.pid).collect();
    overlays.prune(now, &live_pids);

    // Generic idle-demote heuristic: always sample focused app CPU% on >=0.8s intervals so
    // the moment input becomes idle we already know whether it is actively rendering media
    // (>=25% CPU + GPU/audio) or sitting quietly (e.g. reading a web page -> drop to LP-E).
    let dt_focus = ctx
        .last_focus_ticks_ts
        .map(|prev| now.duration_since(prev).as_secs_f64())
        .unwrap_or(0.0);
    if dt_focus >= 0.8 || ctx.last_focus_ticks_ts.is_none() {
        let mut focused_delta_ticks = 0u64;
        let mut next_ticks: HashMap<(i32, u64), u64> = HashMap::with_capacity(procs.len());
        for p in &procs {
            if p.is_kernel_thread {
                continue;
            }
            let key = (p.pid, p.starttime);
            next_ticks.insert(key, p.cpu_ticks);
            if dt_focus >= 0.8
                && policy::process_matches_current_focus(p, overlays)
                && let Some(&prev) = ctx.last_focus_ticks.get(&key)
                && p.cpu_ticks > prev
            {
                focused_delta_ticks += p.cpu_ticks - prev;
            }
        }
        ctx.last_focus_ticks = next_ticks;
        ctx.last_focus_ticks_ts = Some(now);
        if dt_focus >= 0.8 {
            // 100 ticks/sec = 100% of one CPU core
            ctx.last_focused_cpu_pct = (focused_delta_ticks as f64) / dt_focus;
        }
    }
    if overlays.user_input_idle {
        let gpu_active = linux::is_gpu_active();
        let audio_playing = linux::is_audio_playing();
        overlays.idle_media_keep = policy::should_keep_focused_while_idle(
            ctx.last_focused_cpu_pct,
            gpu_active,
            audio_playing,
        );
    } else {
        overlays.idle_media_keep = false;
    }

    // uptime_ticks was already refreshed at the top of reconcile_once.

    // When a terminal window is focused AND active (not demoted on idle), refresh recently-typed PTYs.
    if policy::is_focused_terminal(overlays) && overlays.is_focus_boost_active() {
        let eligible = policy::eligible_terminal_pty_minors(&procs);
        overlays.active_pty_minors =
            linux::resolve_active_pty_minors(&overlays.active_pty_minors, &eligible);
        let ptys = linux::scan_pty_atimes(None).into_iter().map(|(m, _)| m).collect();
        ctx.terminal_watch = Some(policy::TerminalWatch::new(
            &procs,
            ptys,
            eligible,
            overlays.active_pty_minors.clone(),
        ));
    } else {
        overlays.active_pty_minors.clear();
        ctx.terminal_watch = None;
    }

    if let Some(debugfs_pids) = linux::scan_drm_client_pids_debugfs() {
        overlays.drm_client_pids = debugfs_pids;
    } else if full_sweep || overlays.drm_client_pids.is_empty() {
        overlays.drm_client_pids = linux::scan_drm_client_pids_procfs(&procs);
    }

    refresh_active_vt(overlays, cfg);
    let (mut base_profile, mut raw_profile) = linux::read_active_profile();
    let mut on_ac = linux::is_on_ac_power();
    if on_ac != ctx.pp_hotkey.last_on_ac() {
        ctx.pp_hotkey.note_ac_change(on_ac, now);
    }
    let ppd_base = if on_ac && base_profile == PowerProfile::PowerSaver {
        linux::read_ppd_base_profile()
    } else {
        None
    };
    if ctx
        .orphaned_hold
        .poll_due(now, on_ac, base_profile, ppd_base)
        .is_some()
        && let Some(holds) = linux::read_ppd_holds()
        && let Some(restore_target) =
            policy::should_clear_orphaned_low_battery_hold(on_ac, base_profile, ppd_base, &holds)
    {
        // Re-check right before writing so a concurrent user switch to power-saver
        // or AC unplug during the busctl query is not overwritten.
        let (recheck_active, recheck_raw) = linux::read_active_profile();
        let recheck_on_ac = linux::is_on_ac_power();
        let recheck_ppd_base = linux::read_ppd_base_profile();
        on_ac = recheck_on_ac;
        if on_ac != ctx.pp_hotkey.last_on_ac() {
            ctx.pp_hotkey.note_ac_change(on_ac, Instant::now());
        }
        if policy::orphaned_hold_restore_candidate(recheck_on_ac, recheck_active, recheck_ppd_base)
            == Some(restore_target)
        {
            eprintln!(
                "lapmode: clearing orphaned {} power-saver hold on AC -> restoring {}",
                policy::GSD_POWER_APP_ID,
                restore_target.as_str()
            );
            let choices = linux::read_platform_profile_choices();
            ctx.pp_hotkey
                .note_ppd_switch(restore_target, on_ac, &choices, Instant::now());
            match linux::set_ppd_profile(restore_target) {
                Ok(()) => {
                    ctx.orphaned_hold.note_restore_ok(Instant::now());
                    let (new_base, new_raw) = linux::read_active_profile();
                    base_profile = new_base;
                    raw_profile = new_raw;
                }
                Err(e) => {
                    ctx.orphaned_hold.note_restore_err(Instant::now());
                    eprintln!("lapmode: failed to clear orphaned power-saver hold: {e}");
                }
            }
        } else {
            base_profile = recheck_active;
            raw_profile = recheck_raw;
            ctx.orphaned_hold.reset();
        }
    }
    let lid_closed = linux::is_lid_closed();
    if base_profile != ctx.last_base_profile {
        let choices = linux::read_platform_profile_choices();
        ctx.pp_hotkey
            .note_ppd_switch(base_profile, on_ac, &choices, now);
    }
    ctx.last_base_profile = base_profile;
    let effective = overlays.effective_profile_for(base_profile, on_ac, lid_closed, now);
    let profile_changed = ctx.last_effective != Some(effective);
    if profile_changed {
        eprintln!(
            "lapmode: effective profile -> {} (base={}, tuned={}, vt={}, vt_perf={}, turbo={}s, leases={})",
            effective.as_str(),
            base_profile.as_str(),
            raw_profile,
            overlays.active_vt.as_deref().unwrap_or("-"),
            overlays.vt_performance_active,
            overlays.turbo_remaining_secs(now),
            overlays.full_lease_pids.len()
        );
        ctx.last_effective = Some(effective);
    }

    let classes = classify_processes(&procs, cfg, overlays);
    // Release the foreground from background cgroups before the slower per-thread pass.
    let background = cgroup::background_cgroups(&procs, &classes);
    ctx.background_reclaim
        .update(background.iter(), cfg.background_reclaim_free_mb);
    let cgroup_writes = ctx
        .cgroup_steering
        .apply(
            &background,
            cfg.profile_settings_for(effective, on_ac)
                .background_budget_millicpus(topo.all_cpus.len()),
        );
    let idle_quiet = policy::is_idle_quiet(overlays, effective, &procs, &classes, cfg);
    ctx.last_idle_quiet = idle_quiet;

    // Thermal safety watchdog: if a manual fan override is active and CPU package hits >=75C,
    // immediately hand fan control back to EC auto to prevent overheating.
    if ctx.manual_fan_override {
        let therm = linux::read_temps_only();
        if therm.pkg_temp_c.is_some_and(|c| c >= 75.0) {
            eprintln!(
                "lapmode: thermal safety triggered (pkg={:.1}C >= 75C), restoring fans to auto",
                therm.pkg_temp_c.unwrap_or(0.0)
            );
            let _ = linux::set_dual_fan_levels("auto", "auto");
            ctx.manual_fan_override = false;
        }
    }

    let desired_sysfs = PolicyState::desired_sysfs(
        effective,
        on_ac,
        idle_quiet,
        overlays.lpe_max_mhz_override,
        overlays.turbo_override,
        cfg,
        topo,
    );
    let mut sysfs_writes = 0usize;
    if let Some(target_pp) = policy::desired_platform_profile_override(base_profile, effective) {
        if ctx.platform_profile_restore.is_none()
            && let Some(cur_pp) = linux::read_platform_profile()
        {
            ctx.platform_profile_restore = Some((cur_pp, base_profile, on_ac));
        }
        if linux::write_platform_profile(target_pp) {
            ctx.pp_hotkey.note_internal_write(target_pp, now);
            ctx.drain_platform_profile = true;
            sysfs_writes += 1;
        }
    } else if let Some((saved_pp, saved_base, saved_on_ac)) = ctx.platform_profile_restore.take() {
        let choices = linux::read_platform_profile_choices();
        if let Some(restore_pp) = policy::resolve_platform_profile_restore(
            base_profile,
            on_ac,
            &saved_pp,
            saved_base,
            saved_on_ac,
            &choices,
        ) && linux::write_platform_profile(&restore_pp)
        {
            ctx.pp_hotkey.note_internal_write(&restore_pp, now);
            ctx.drain_platform_profile = true;
            sysfs_writes += 1;
        }
    } else if !ctx.pp_hotkey.is_settling(now)
        && ctx.last_drift_fix.is_none_or(|t| {
            now.duration_since(t) >= Duration::from_secs(policy::PLATFORM_PROFILE_DRIFT_RETRY_SECS)
        })
        && let Some(cur_pp) = linux::read_platform_profile()
        && let Some(target_pp) = policy::platform_profile_drift_fix(
            base_profile,
            effective,
            on_ac,
            &cur_pp,
            &linux::read_platform_profile_choices(),
        )
    {
        ctx.last_drift_fix = Some(now);
        eprintln!("lapmode: platform_profile drifted to {cur_pp}, restoring {target_pp}");
        if linux::write_platform_profile(&target_pp) {
            ctx.pp_hotkey.note_internal_write(&target_pp, now);
            ctx.drain_platform_profile = true;
            sysfs_writes += 1;
        }
    }
    sysfs_writes += linux::apply_sysfs(&desired_sysfs);
    let power_limit_w = cfg
        .profile_settings_for(effective, on_ac)
        .package_power_limit_w;
    if ctx.power_limit.apply(power_limit_w) {
        eprintln!("lapmode: package power limit -> {power_limit_w} W (0 = firmware default)");
        sysfs_writes += 1;
    }
    let want_kbd_off = cfg
        .profile_settings_for(base_profile, on_ac)
        .kbd_backlight_off;
    if want_kbd_off != ctx.kbd_eco.is_active() {
        let cur_kbd = linux::read_kbd_backlights();
        for (name, val) in ctx.kbd_eco.reconcile(want_kbd_off, &cur_kbd) {
            if linux::write_kbd_backlight(&name, val) {
                sysfs_writes += 1;
                eprintln!("lapmode: kbd_backlight {name} -> {val}");
            }
        }
    }
    let eff_bg_pool = overlays.effective_other_cpus(effective, on_ac, idle_quiet, cfg);

    // Cache clean P-core / LP-E app lists for zero-overhead STATUS / GNOME monitor queries
    {
        let mut p_groups: BTreeMap<String, usize> = BTreeMap::new();
        let mut e_groups: BTreeMap<String, usize> = BTreeMap::new();
        let is_perf = effective == PowerProfile::Performance;
        for p in &procs {
            if p.is_kernel_thread {
                continue;
            }
            let name = app_group_name(p);
            if tui::is_noise_app(&name, cfg) {
                continue;
            }
            match classes.get(&p.pid).copied().unwrap_or(ProcessClass::Exempt) {
                ProcessClass::Vip => {
                    *p_groups.entry(name).or_default() += 1;
                }
                ProcessClass::BackgroundDrm | ProcessClass::Other => {
                    if is_perf {
                        *p_groups.entry(name).or_default() += 1;
                    } else {
                        *e_groups.entry(name).or_default() += 1;
                    }
                }
                ProcessClass::Exempt => {}
            }
        }
        let fmt_groups = |map: BTreeMap<String, usize>, limit: usize| -> Vec<String> {
            let mut out: Vec<String> = map
                .into_iter()
                .map(|(k, v)| if v > 1 { format!("{k}({v})") } else { k })
                .collect();
            if out.len() > limit {
                let extra = out.len() - limit;
                out.truncate(limit);
                out.push(format!("+{extra}"));
            }
            out
        };
        ctx.last_p_apps = fmt_groups(p_groups, 6);
        ctx.last_e_apps = fmt_groups(e_groups, 6);
    }

    // Record battery + RAPL + per-app CPU energy (at most once per second)
    let unix_ts = linux::unix_now_secs();
    if unix_ts > ctx.last_energy_ts {
        let bat = linux::read_battery_sample();
        let rapl = linux::read_rapl_sample();
        if let (Some(prev_ts), Some(cur_uj)) = (ctx.last_rapl_ts, rapl.package_uj) {
            let dt = now.duration_since(prev_ts).as_secs_f64();
            if dt >= 0.3 && dt <= 60.0 {
                let d_uj = rapl_delta_uj(
                    ctx.last_rapl_pkg_uj,
                    Some(cur_uj),
                    rapl.package_max_uj.or(ctx.last_rapl_pkg_max_uj),
                );
                if d_uj > 0 {
                    ctx.last_pkg_now_mw = ((d_uj as f64 / dt) / 1000.0).round() as u64;
                }
            }
        }
        if rapl.package_uj.is_some() {
            ctx.last_rapl_pkg_uj = rapl.package_uj;
            ctx.last_rapl_pkg_max_uj = rapl.package_max_uj;
            ctx.last_rapl_ts = Some(now);
        }
        ctx.energy
            .record_sample(unix_ts, bat, rapl, &procs, &classes);
        // Keep 8-minute rolling sparkline history warm in the background (zero-EC temps only)
        let therm_bg = linux::read_temps_only();
        let bat_w = bat.power_now_uw as f64 / 1_000_000.0;
        let bat_graph_w = (bat_w > 0.1).then_some(bat_w);
        let pkg_graph_w = (ctx.last_pkg_now_mw > 50).then_some(ctx.last_pkg_now_mw as f64 / 1000.0);
        ctx.telemetry.push(
            unix_ts,
            bat_graph_w,
            pkg_graph_w,
            therm_bg.pkg_temp_c,
            therm_bg.skin_temp_c,
        );
        ctx.last_energy_ts = unix_ts;
        if now.duration_since(ctx.last_history_save) >= Duration::from_secs(120) {
            save_energy_history(&ctx.energy);
            ctx.last_history_save = now;
        }
    }

    // Drop dead PIDs from our stamp cache
    ctx.applied_pids.retain(|pid, _| live_pids.contains(pid));

    let do_prune_threads = full_sweep || profile_changed;
    let mut live_keys: HashSet<ThreadKey> = if do_prune_threads {
        HashSet::with_capacity(procs.len() * 4)
    } else {
        HashSet::new()
    };
    let mut updated_threads = 0usize;

    // Apply VIP processes (compositor + focused app) FIRST so wakeups from Balanced Idle
    // restore P-cores in <1 ms even when 1,500+ background threads are also changing pools.
    for vip_pass in [true, false] {
        for p in &procs {
            if p.is_kernel_thread {
                continue;
            }
            let class = classes.get(&p.pid).copied().unwrap_or(ProcessClass::Exempt);
            if (class == ProcessClass::Vip) != vip_pass {
                continue;
            }
            if class == ProcessClass::Exempt && ctx.state.tracked_count() == 0 {
                continue;
            }

            let stamp = AppliedPidStamp {
                starttime: p.starttime,
                num_threads: p.num_threads,
                class,
                profile: effective,
                on_ac,
                idle_quiet,
                bg_pool: eff_bg_pool,
            };

            // Fast path: skip walking `/proc/<pid>/task` completely if this PID's identity,
            // thread count, classification, active profile, AC state, idle state, and BG pool are unchanged.
            if !do_prune_threads && ctx.applied_pids.get(&p.pid) == Some(&stamp) {
                continue;
            }

            let threads = linux::list_process_threads(p.pid);
            for t in threads {
                if do_prune_threads {
                    live_keys.insert(t.key);
                }
                if let Some(target) = ctx.state.plan_thread(
                    t.key,
                    class,
                    t.nice,
                    effective,
                    on_ac,
                    idle_quiet,
                    overlays.bg_pool_override,
                    cfg,
                ) && linux::apply_thread_target(t.key.tid, t.nice, &target, topo)
                {
                    updated_threads += 1;
                }
            }
            ctx.applied_pids.insert(p.pid, stamp);
        }
    }

    if do_prune_threads {
        ctx.state.retain_live(&live_keys);
        ctx.last_full_sweep = now;
    }

    if profile_changed || sysfs_writes > 0 || cgroup_writes > 0 || updated_threads > 0 {
        let idle_tag = if idle_quiet {
            " idle=quiet(p-sleep)"
        } else if overlays.user_input_idle {
            if overlays.idle_media_keep {
                " idle=media"
            } else {
                " idle=vip"
            }
        } else {
            ""
        };
        eprintln!(
            "lapmode: reconciled effective={} focus={}{idle_tag} sysfs_writes={} cgroup_writes={} updated_threads={} tracked={}",
            effective.as_str(),
            overlays.focus_label().as_deref().unwrap_or("fallback"),
            sysfs_writes,
            cgroup_writes,
            updated_threads,
            ctx.state.tracked_count()
        );
    }
}

fn save_energy_history(energy: &EnergyTracker) {
    let path = Path::new(ENERGY_HISTORY_PATH);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, energy.serialize_history());
}

fn restore_all(state: &mut PolicyState, topo: &CpuTopology) {
    let restores = state.drain_restore_all();
    for (key, target) in restores {
        let _ = linux::apply_thread_target(key.tid, 99, &target, topo);
    }
    linux::restore_cpu_freq_limits(topo);
}

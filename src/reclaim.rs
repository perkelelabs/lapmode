//! Keeps memory free by reclaiming ahead of time from background cgroups only.
//!
//! When free memory runs out, the kernel reclaims from everything: it swaps out the focused app
//! and makes the GPU driver back up its buffers. Restoring those holds the DRM reservation locks
//! that the compositor waits on, which freezes the desktop for up to seconds. Reclaim through
//! `memory.reclaim` stays inside the given cgroup and does not invoke GPU shrinkers.
//!
//! Writes to `memory.reclaim` block until done, so they run on their own low-priority thread.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const MIB: u64 = 1024 * 1024;
/// Small enough that a change of focus takes effect quickly.
const STEP_MIB: u64 = 128;
/// Below this much reclaimable page cache, background process memory is swapped out instead.
const MIN_FILE_MIB: u64 = 256;
const IDLE_POLL: Duration = Duration::from_secs(1);
const BUSY_POLL: Duration = Duration::from_millis(200);
/// Pause after a cgroup had nothing more to give.
const RETRY_AFTER: Duration = Duration::from_secs(5);
const LOG_EVERY: Duration = Duration::from_secs(60);
const WORKER_NICE: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Usage {
    file_mib: u64,
    anon_mib: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Anon,
}

/// Start below the target and continue up to it, so that reclaim does not flap.
fn should_reclaim(active: bool, free_mib: u64, target_mib: u64) -> bool {
    target_mib > 0 && free_mib < if active { target_mib } else { target_mib * 2 / 3 }
}

/// The largest background user of page cache, or of process memory once page cache is used up.
fn pick(usages: &[Usage]) -> Option<(usize, Kind)> {
    let by = |f: fn(&Usage) -> u64| (0..usages.len()).max_by_key(|&i| f(&usages[i]));
    let file = by(|u| u.file_mib)?;
    if usages[file].file_mib >= MIN_FILE_MIB {
        return Some((file, Kind::File));
    }
    let anon = by(|u| u.anon_mib)?;
    (usages[anon].anon_mib >= STEP_MIB).then_some((anon, Kind::Anon))
}

fn request(kind: Kind) -> String {
    let swappiness = match kind {
        Kind::File => 0,
        Kind::Anon => 100,
    };
    format!("{}M swappiness={swappiness}", STEP_MIB)
}

fn parse_usage(stat: &str) -> Usage {
    let sum = |keys: [&str; 2]| {
        stat.lines()
            .filter_map(|l| l.split_once(' '))
            .filter(|(k, _)| keys.contains(k))
            .filter_map(|(_, v)| v.parse::<u64>().ok())
            .sum::<u64>()
            / MIB
    };
    Usage {
        file_mib: sum(["active_file", "inactive_file"]),
        anon_mib: sum(["active_anon", "inactive_anon"]),
    }
}

fn parse_free_mib(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("MemFree:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kib / 1024)
}

#[derive(Debug, Default)]
struct Shared {
    cgroups: Vec<String>,
    target_mib: u64,
}

/// Handle used by the daemon loop to publish the current background cgroups.
pub struct BackgroundReclaim {
    shared: Arc<Mutex<Shared>>,
}

impl BackgroundReclaim {
    pub fn start() -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let worker = Arc::clone(&shared);
        if let Err(e) = thread::Builder::new()
            .name("lapmode-reclaim".into())
            .spawn(move || run(&worker))
        {
            eprintln!("lapmode: failed to start background reclaim: {e}");
        }
        Self { shared }
    }

    /// `target_mib` is the free memory to maintain (`0` = off).
    pub fn update<'a>(&self, cgroups: impl Iterator<Item = &'a String>, target_mib: u64) {
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        shared.cgroups = cgroups.cloned().collect();
        shared.target_mib = target_mib;
    }
}

fn cgroup_dir(cgroup: &str) -> PathBuf {
    Path::new(CGROUP_ROOT).join(cgroup.trim_start_matches('/'))
}

fn run(shared: &Mutex<Shared>) {
    // SAFETY: plain syscalls; the thread id refers to this thread.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, WORKER_NICE);
    }
    let mut active = false;
    let mut exhausted: Vec<(String, Instant)> = Vec::new();
    let mut reclaimed_mib = 0;
    let mut last_log: Option<Instant> = None;
    loop {
        let free_mib = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| parse_free_mib(&s))
            .unwrap_or(u64::MAX);
        let (cgroups, target_mib) = {
            let s = shared.lock().unwrap_or_else(PoisonError::into_inner);
            active = should_reclaim(active, free_mib, s.target_mib);
            let cgroups = if active { s.cgroups.clone() } else { Vec::new() };
            (cgroups, s.target_mib)
        };
        let now = Instant::now();
        if reclaimed_mib > 0 && last_log.is_none_or(|t| now.duration_since(t) >= LOG_EVERY) {
            eprintln!("lapmode: reclaimed {reclaimed_mib} MiB from background cgroups");
            reclaimed_mib = 0;
            last_log = Some(now);
        }
        if !active {
            // Watch closely while free memory is getting near the target.
            let near = target_mib > 0 && free_mib < target_mib.saturating_mul(2);
            thread::sleep(if near { BUSY_POLL } else { IDLE_POLL });
            continue;
        }

        exhausted.retain(|(_, t)| now.duration_since(*t) < RETRY_AFTER);
        let (names, usages): (Vec<_>, Vec<_>) = cgroups
            .into_iter()
            .filter(|cg| !exhausted.iter().any(|(e, _)| e == cg))
            .filter_map(|cg| {
                let stat = fs::read_to_string(cgroup_dir(&cg).join("memory.stat")).ok()?;
                Some((cg, parse_usage(&stat)))
            })
            .unzip();
        let Some((i, kind)) = pick(&usages) else {
            thread::sleep(IDLE_POLL);
            continue;
        };
        match fs::write(cgroup_dir(&names[i]).join("memory.reclaim"), request(kind)) {
            Ok(()) => reclaimed_mib += STEP_MIB,
            // EAGAIN: less than requested could be reclaimed.
            Err(_) => exhausted.push((names[i].clone(), now)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(file_mib: u64, anon_mib: u64) -> Usage {
        Usage { file_mib, anon_mib }
    }

    #[test]
    fn reclaim_starts_low_and_stops_at_target() {
        assert!(!should_reclaim(false, 1100, 1536));
        assert!(should_reclaim(false, 1000, 1536));
        assert!(should_reclaim(true, 1100, 1536));
        assert!(!should_reclaim(true, 1536, 1536));
        assert!(!should_reclaim(true, 0, 0));
    }

    #[test]
    fn page_cache_goes_before_process_memory() {
        assert_eq!(pick(&[usage(300, 9000), usage(4000, 10)]), Some((1, Kind::File)));
        assert_eq!(pick(&[usage(100, 200), usage(50, 9000)]), Some((1, Kind::Anon)));
        assert_eq!(pick(&[usage(100, 50)]), None);
        assert_eq!(pick(&[]), None);
        assert_eq!(request(Kind::File), "128M swappiness=0");
    }

    #[test]
    fn parses_kernel_files() {
        let stat = "anon 1\nfile 2\ninactive_anon 1048576\nactive_anon 2097152\n\
                    inactive_file 4194304\nactive_file 1048576\nunevictable 9\n";
        assert_eq!(parse_usage(stat), usage(5, 3));
        assert_eq!(
            parse_free_mib("MemTotal: 32337916 kB\nMemFree:          263844 kB\n"),
            Some(257)
        );
        assert_eq!(parse_free_mib(""), None);
    }
}

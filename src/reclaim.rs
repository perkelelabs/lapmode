//! Keeps memory free by reclaiming ahead of time from background cgroups only.
//!
//! When free memory runs out, the kernel reclaims from everything: it swaps out the focused app
//! and makes the GPU driver back up its buffers. Restoring those holds the DRM reservation locks
//! that the compositor waits on, which freezes the desktop for up to seconds. Reclaim through
//! `memory.reclaim` stays inside the given cgroup and does not invoke GPU shrinkers.
//!
//! A fast allocator can outrun that, so while memory is short, background cgroups are also capped
//! at their current size with `memory.high`. The kernel then makes the growing process itself
//! reclaim and wait, on return to user space where it holds no kernel locks. Nothing is killed.
//!
//! Writes to `memory.reclaim` block until done, so they run on their own low-priority thread.
//! Caps are changed only under the lock, which lets the daemon loop lift them on a focus change.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const STATE_PATH: &str = "/run/lapmode/memory-high.tsv";
const MIB: u64 = 1024 * 1024;
/// Small enough that a change of focus takes effect quickly.
const STEP_MIB: u64 = 128;
/// Below this much reclaimable page cache, background process memory is swapped out instead.
const MIN_FILE_MIB: u64 = 256;
/// Capping small cgroups gains nothing.
const MIN_CAPPED_MIB: u64 = 256;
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

/// `memory.high` caps in effect, with the original values. Mirrored to `/run` to survive a crash.
#[derive(Debug)]
struct Caps {
    root: PathBuf,
    state_path: PathBuf,
    originals: BTreeMap<String, String>,
}

impl Caps {
    fn load(root: PathBuf, state_path: PathBuf) -> Self {
        let originals = fs::read_to_string(&state_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(high, cg)| (cg.to_string(), high.to_string()))
            .collect();
        Self {
            root,
            state_path,
            originals,
        }
    }

    fn dir(&self, cgroup: &str) -> PathBuf {
        self.root.join(cgroup.trim_start_matches('/'))
    }

    /// Cap every given cgroup at its current size, unless it is small or already limited lower.
    fn cap(&mut self, cgroups: &[String]) {
        let mut writes = Vec::new();
        for cg in cgroups {
            if self.originals.contains_key(cg) {
                continue;
            }
            let dir = self.dir(cg);
            let read = |name| fs::read_to_string(dir.join(name)).ok();
            let (Some(current), Some(high)) = (
                read("memory.current").and_then(|s| s.trim().parse::<u64>().ok()),
                read("memory.high"),
            ) else {
                continue;
            };
            let high = high.trim();
            // "max" does not parse and means unlimited.
            let already_lower = high.parse::<u64>().is_ok_and(|h| h <= current);
            if current < MIN_CAPPED_MIB * MIB || already_lower {
                continue;
            }
            self.originals.insert(cg.clone(), high.to_string());
            writes.push((dir, current));
        }
        if writes.is_empty() {
            return;
        }
        // Record the originals before changing anything.
        self.save();
        for (dir, current) in writes {
            let _ = write_high(&dir, &current.to_string());
        }
    }

    /// Lift the caps of all cgroups that `keep` rejects.
    fn release(&mut self, keep: impl Fn(&String) -> bool) {
        let release: Vec<String> = self.originals.keys().filter(|cg| !keep(cg)).cloned().collect();
        let before = self.originals.len();
        for cg in release {
            let dir = self.dir(&cg);
            if !dir.exists() || write_high(&dir, &self.originals[&cg]).is_ok() {
                self.originals.remove(&cg);
            }
        }
        if self.originals.len() != before {
            self.save();
        }
    }

    fn save(&self) {
        let body: String = self
            .originals
            .iter()
            .map(|(cg, high)| format!("{high}\t{cg}\n"))
            .collect();
        if let Err(e) = fs::write(&self.state_path, body) {
            eprintln!("lapmode: failed to save memory cap state: {e}");
        }
    }
}

/// Non-blocking, so that the kernel sets the limit without reclaiming in this thread.
fn write_high(dir: &Path, value: &str) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(dir.join("memory.high"))?
        .write_all(value.as_bytes())
}

#[derive(Debug)]
struct Shared {
    cgroups: Vec<String>,
    target_mib: u64,
    caps: Caps,
}

/// Handle used by the daemon loop to publish the current background cgroups.
pub struct BackgroundReclaim {
    shared: Arc<Mutex<Shared>>,
}

impl BackgroundReclaim {
    pub fn start() -> Self {
        let mut caps = Caps::load(CGROUP_ROOT.into(), STATE_PATH.into());
        // Left behind by a crash.
        caps.release(|_| false);
        let shared = Arc::new(Mutex::new(Shared {
            cgroups: Vec::new(),
            target_mib: 0,
            caps,
        }));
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
        let Shared { cgroups, caps, .. } = &mut *shared;
        caps.release(|cg| target_mib > 0 && cgroups.contains(cg));
    }

    /// Stop reclaiming and restore all original limits.
    pub fn stop(&self) {
        self.update(std::iter::empty(), 0);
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
            let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let s = &mut *s;
            active = should_reclaim(active, free_mib, s.target_mib);
            if active {
                s.caps.cap(&s.cgroups);
            } else {
                s.caps.release(|_| false);
            }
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
    fn caps_are_applied_lifted_and_recovered() {
        let root = std::env::temp_dir().join(format!("lapmode-caps-{}", std::process::id()));
        let high = |cg: &str| fs::read_to_string(root.join(cg).join("memory.high")).unwrap();
        for (cg, current, limit) in [
            ("build", 4000 * MIB, "max".to_string()),
            ("own", 4000 * MIB, (5000 * MIB).to_string()),
            ("lower", 4000 * MIB, (1000 * MIB).to_string()),
            ("small", 10 * MIB, "max".to_string()),
        ] {
            fs::create_dir_all(root.join(cg)).unwrap();
            fs::write(root.join(cg).join("memory.current"), format!("{current}\n")).unwrap();
            fs::write(root.join(cg).join("memory.high"), format!("{limit}\n")).unwrap();
        }
        let all: Vec<String> = ["/build", "/own", "/lower", "/small", "/gone"]
            .map(String::from)
            .to_vec();
        let state = root.join("state");
        let mut caps = Caps::load(root.clone(), state.clone());
        caps.cap(&all);
        assert_eq!(high("build"), (4000 * MIB).to_string());
        assert_eq!(high("own"), (4000 * MIB).to_string());
        assert_eq!(high("lower").trim(), (1000 * MIB).to_string());
        assert_eq!(high("small").trim(), "max");

        // A focused cgroup is released while the others stay capped.
        caps.release(|cg| cg != "/build");
        assert_eq!(high("build"), "max");
        assert_eq!(high("own"), (4000 * MIB).to_string());

        // A restarted daemon restores what the crashed one had capped.
        let mut restarted = Caps::load(root.clone(), state);
        restarted.release(|_| false);
        assert_eq!(high("own"), (5000 * MIB).to_string());
        assert!(restarted.originals.is_empty());
        fs::remove_dir_all(&root).unwrap();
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

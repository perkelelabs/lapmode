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
//! Reclaim only helps when the memory is cold. A build that needs all of its memory reads evicted
//! pages straight back, which burns CPU, disk, and battery without freeing anything. Each cgroup
//! is therefore judged by its refaults: one that takes its memory back is left alone for a while,
//! and its cap gets limited headroom so that it does not thrash against the cap instead.
//!
//! Writes to `memory.reclaim` block until done, so they run on their own low-priority thread.
//! Caps are changed only under the lock, which lets the daemon loop lift them on a focus change.

use std::collections::{BTreeMap, HashMap};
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
/// Refaults trail reclaim, so they are compared over at least this long.
const JUDGE_AFTER: Duration = Duration::from_secs(2);
/// Less than this says nothing about how cold the memory is.
const MIN_JUDGED_MIB: u64 = 256;
/// How much to take from a cgroup that thrashed before until it is judged again.
const PROBE_MIB: u64 = 512;
/// First pause of a thrashing cgroup. Doubles each time it thrashes again.
const THRASH_PAUSE: Duration = Duration::from_secs(10);
const MAX_THRASH_LEVEL: u32 = 4;
/// Growth allowed to a thrashing cgroup per pause.
const THRASH_HEADROOM_MIB: u64 = 1024;
/// Forget cgroups not reclaimed from for this long.
const FORGET_AFTER: Duration = Duration::from_secs(300);
/// Rest this many times the duration of each step, which limits the worker to a quarter of a CPU.
/// Swapping out process memory is slow to compress and would otherwise keep a core busy.
const REST_FACTOR: u32 = 3;
const MAX_REST: Duration = Duration::from_secs(3);
const LOG_EVERY: Duration = Duration::from_secs(60);
const WORKER_NICE: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Usage {
    file_mib: u64,
    anon_mib: u64,
    /// Total memory read back after eviction since the cgroup was created.
    refault_mib: u64,
}

/// Decides when a cgroup may be reclaimed from, by how much of its memory it takes back.
#[derive(Debug)]
struct Tracker {
    last_used: Instant,
    paused_until: Option<Instant>,
    /// Consecutive times the cgroup thrashed (`0` = its memory is cold).
    level: u32,
    window_start: Instant,
    window_refault_mib: u64,
    window_taken_mib: u64,
}

impl Tracker {
    fn new(now: Instant) -> Self {
        Self {
            last_used: now,
            paused_until: None,
            level: 0,
            window_start: now,
            window_refault_mib: 0,
            window_taken_mib: 0,
        }
    }

    fn ready(&self, now: Instant) -> bool {
        self.paused_until.is_none_or(|t| now >= t)
            && (self.level == 0 || self.window_taken_mib < PROBE_MIB)
    }

    /// Record a finished step. `refault_mib` is the counter from before the step.
    fn took(&mut self, now: Instant, refault_mib: u64) {
        if self.window_taken_mib == 0 {
            self.window_start = now;
            self.window_refault_mib = refault_mib;
        }
        self.window_taken_mib += STEP_MIB;
        self.last_used = now;
    }

    fn pause(&mut self, now: Instant, pause: Duration) {
        self.paused_until = Some(now + pause);
        self.last_used = now;
    }

    /// Close a finished window. Returns true if the cgroup took most of its memory back.
    fn judge(&mut self, now: Instant, refault_mib: u64) -> bool {
        if self.window_taken_mib == 0 || now.duration_since(self.window_start) < JUDGE_AFTER {
            return false;
        }
        let taken = std::mem::take(&mut self.window_taken_mib);
        if taken < MIN_JUDGED_MIB {
            return false;
        }
        let refaulted = refault_mib.saturating_sub(self.window_refault_mib);
        if refaulted * 2 < taken {
            self.level = 0;
            return false;
        }
        self.pause(now, THRASH_PAUSE * 2u32.pow(self.level));
        self.level = (self.level + 1).min(MAX_THRASH_LEVEL);
        true
    }

    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.last_used) >= FORGET_AFTER
    }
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

/// How long to rest after a step that took `step`. No rest once free memory is nearly gone.
fn rest_after(step: Duration, free_mib: u64, target_mib: u64) -> Duration {
    if free_mib < target_mib / 3 {
        Duration::ZERO
    } else {
        (step * REST_FACTOR).min(MAX_REST)
    }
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
    let sum = |keys: [&str; 2]| -> u64 {
        stat.lines()
            .filter_map(|l| l.split_once(' '))
            .filter(|(k, _)| keys.contains(k))
            .filter_map(|(_, v)| v.parse::<u64>().ok())
            .sum()
    };
    Usage {
        file_mib: sum(["active_file", "inactive_file"]) / MIB,
        anon_mib: sum(["active_anon", "inactive_anon"]) / MIB,
        // Counted in pages, unlike the sizes above.
        refault_mib: sum(["workingset_refault_file", "workingset_refault_anon"]) * page_size()
            / MIB,
    }
}

fn page_size() -> u64 {
    // SAFETY: plain libc query without pointers.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(size).unwrap_or(4096)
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

    /// Cap every given cgroup at its current size plus `headroom_mib`, unless it is small or
    /// already limited lower.
    fn cap(&mut self, cgroups: &[String], headroom_mib: impl Fn(&str) -> u64) {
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
            let limit = current + headroom_mib(cg) * MIB;
            // "max" does not parse and means unlimited.
            let already_lower = high.parse::<u64>().is_ok_and(|h| h <= limit);
            if current < MIN_CAPPED_MIB * MIB || already_lower {
                continue;
            }
            self.originals.insert(cg.clone(), high.to_string());
            writes.push((dir, limit));
        }
        if writes.is_empty() {
            return;
        }
        // Record the originals before changing anything.
        self.save();
        for (dir, limit) in writes {
            let _ = write_high(&dir, &limit.to_string());
        }
    }

    /// Let a capped cgroup grow by `headroom_mib` from its current size, up to its own limit.
    fn raise(&self, cgroup: &str, headroom_mib: u64) {
        let Some(original) = self.originals.get(cgroup) else {
            return;
        };
        let dir = self.dir(cgroup);
        let Some(current) = fs::read_to_string(dir.join("memory.current"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
        else {
            return;
        };
        let own = original.parse().unwrap_or(u64::MAX);
        let limit = (current + headroom_mib * MIB).min(own);
        let _ = write_high(&dir, &limit.to_string());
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
    let mut trackers: HashMap<String, Tracker> = HashMap::new();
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
                s.caps.cap(&s.cgroups, |cg| match trackers.get(cg) {
                    Some(t) if t.level > 0 => THRASH_HEADROOM_MIB,
                    _ => 0,
                });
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

        trackers.retain(|_, t| !t.expired(now));
        let mut names = Vec::new();
        let mut usages = Vec::new();
        for cg in cgroups {
            let Ok(stat) = fs::read_to_string(cgroup_dir(&cg).join("memory.stat")) else {
                continue;
            };
            let usage = parse_usage(&stat);
            if let Some(tracker) = trackers.get_mut(&cg) {
                if tracker.judge(now, usage.refault_mib) {
                    let s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    s.caps.raise(&cg, THRASH_HEADROOM_MIB);
                }
                if !tracker.ready(now) {
                    continue;
                }
            }
            names.push(cg);
            usages.push(usage);
        }
        let Some((i, kind)) = pick(&usages) else {
            thread::sleep(IDLE_POLL);
            continue;
        };
        let step_start = Instant::now();
        let result = fs::write(cgroup_dir(&names[i]).join("memory.reclaim"), request(kind));
        let tracker = trackers
            .entry(names[i].clone())
            .or_insert_with(|| Tracker::new(now));
        match result {
            Ok(()) => {
                reclaimed_mib += STEP_MIB;
                tracker.took(now, usages[i].refault_mib);
            }
            // EAGAIN: less than requested could be reclaimed.
            Err(_) => tracker.pause(now, RETRY_AFTER),
        }
        thread::sleep(rest_after(step_start.elapsed(), free_mib, target_mib));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(file_mib: u64, anon_mib: u64) -> Usage {
        Usage {
            file_mib,
            anon_mib,
            refault_mib: 0,
        }
    }

    #[test]
    fn steps_are_paced_unless_memory_is_nearly_gone() {
        let ms = Duration::from_millis;
        assert_eq!(rest_after(ms(40), 1200, 1536), ms(120));
        assert_eq!(rest_after(ms(9000), 1200, 1536), MAX_REST);
        assert_eq!(rest_after(ms(900), 500, 1536), Duration::ZERO);
    }

    #[test]
    fn cold_memory_is_reclaimed_without_pauses() {
        let start = Instant::now();
        let mut t = Tracker::new(start);
        for i in 0..100 {
            let now = start + Duration::from_millis(100 * i);
            // An eighth is read back.
            assert!(!t.judge(now, 1000 + i * STEP_MIB / 8));
            assert!(t.ready(now));
            t.took(now, 1000 + i * STEP_MIB / 8);
        }
        assert_eq!(t.level, 0);
    }

    #[test]
    fn thrashing_cgroup_is_left_alone_for_longer_each_time() {
        let mut now = Instant::now();
        let mut refault = 5000;
        let mut t = Tracker::new(now);
        for pause_secs in [10, 20, 40, 80, 160, 160] {
            assert!(t.ready(now));
            for _ in 0..PROBE_MIB / STEP_MIB {
                t.took(now, refault);
            }
            // Once it has thrashed, only a small probe is taken before the verdict.
            assert_eq!(t.ready(now), t.level == 0);
            refault += PROBE_MIB * 3 / 4;
            assert!(!t.judge(now + Duration::from_secs(1), refault));
            now += JUDGE_AFTER;
            assert!(t.judge(now, refault));
            assert!(!t.ready(now + Duration::from_secs(pause_secs - 1)));
            now += Duration::from_secs(pause_secs);
        }
        // Its memory has gone cold: back to normal.
        for _ in 0..PROBE_MIB / STEP_MIB {
            t.took(now, refault);
        }
        assert!(!t.judge(now + JUDGE_AFTER, refault));
        assert_eq!(t.level, 0);
        assert!(t.ready(now + JUDGE_AFTER));
        assert!(t.expired(now + FORGET_AFTER));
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
        caps.cap(&all, |_| 0);
        assert_eq!(high("build"), (4000 * MIB).to_string());
        assert_eq!(high("own"), (4000 * MIB).to_string());
        assert_eq!(high("lower").trim(), (1000 * MIB).to_string());
        assert_eq!(high("small").trim(), "max");

        // Headroom never exceeds the cgroup's own limit, and uncapped cgroups are left alone.
        caps.raise("/build", 1024);
        caps.raise("/own", 1024);
        caps.raise("/small", 1024);
        assert_eq!(high("build"), (5024 * MIB).to_string());
        assert_eq!(high("own"), (5000 * MIB).to_string());
        assert_eq!(high("small").trim(), "max");

        // A focused cgroup is released while the others stay capped.
        caps.release(|cg| cg != "/build");
        assert_eq!(high("build"), "max");
        assert_eq!(high("own"), (5000 * MIB).to_string());

        // Capped again with headroom.
        caps.release(|_| false);
        caps.cap(&all, |cg| if cg == "/own" { 512 } else { 0 });
        assert_eq!(high("own"), (4512 * MIB).to_string());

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
                    inactive_file 4194304\nactive_file 1048576\nunevictable 9\n\
                    workingset_refault_anon 1024\nworkingset_refault_file 3072\n";
        let expected = Usage {
            refault_mib: 4096 * page_size() / MIB,
            ..usage(5, 3)
        };
        assert_eq!(parse_usage(stat), expected);
        assert_eq!(
            parse_free_mib("MemTotal: 32337916 kB\nMemFree:          263844 kB\n"),
            Some(257)
        );
        assert_eq!(parse_free_mib(""), None);
    }
}

//! Cgroup-level CPU steering.
//!
//! `nice` only orders tasks inside one cgroup, and systemd puts every app, terminal pane, and
//! container in its own. Background-only cgroups therefore get a low `cpu.weight` and a
//! `cpu.max` budget.
//!
//! They are deliberately neither `cpu.idle` nor pinned to a few cores: background tasks share
//! kernel locks (btrfs trees, DRM reservations) with the focused app, and a starved lock holder
//! stalls the foreground for as long as it waits for a CPU. `cpu.max` throttles tasks only on
//! return to user space, where they hold no kernel locks, so the budget keeps cores free
//! without causing that priority inversion.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::policy::{ProcessClass, ProcessSnapshot, is_container_cgroup};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const STATE_PATH: &str = "/run/lapmode/cgroup-idle.tsv";
const DEFAULT_WEIGHT: u32 = 100;
const BACKGROUND_WEIGHT: u32 = 20;
const DEFAULT_MAX: &str = "max 100000";
/// Short enough that a spent budget delays background work by milliseconds, not a full 100 ms.
const QUOTA_PERIOD_US: u64 = 10_000;

/// Steerable cgroups of a process: every node below `user@<uid>.service` down to and including
/// its systemd unit. Shared top-level slices and cgroups nested inside a unit are left out.
fn steerable_nodes(cgroup: &str) -> Vec<String> {
    let path = cgroup.strip_prefix("0::").unwrap_or(cgroup);
    let mut nodes = Vec::new();
    let mut prefix = String::new();
    let mut in_user_manager = false;
    let mut top_level = true;
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        prefix.push('/');
        prefix.push_str(seg);
        if !in_user_manager {
            in_user_manager = seg.starts_with("user@") && seg.ends_with(".service");
            continue;
        }
        if top_level && matches!(seg, "session.slice" | "init.scope") {
            return Vec::new();
        }
        if !(top_level && seg == "app.slice") {
            nodes.push(prefix.clone());
        }
        top_level = false;
        if !seg.ends_with(".slice") {
            break;
        }
    }
    nodes
}

/// Topmost cgroups whose processes are all background work. Units holding a VIP, exempt, or DRM client
/// process keep their normal weight (DRM clients share locks with the compositor). Containers
/// are always background unless explicitly boosted, whatever their processes are called.
pub fn background_cgroups(
    procs: &[ProcessSnapshot],
    classes: &HashMap<i32, ProcessClass>,
) -> BTreeSet<String> {
    let mut background = BTreeSet::new();
    let mut foreground = BTreeSet::new();
    for p in procs.iter().filter(|p| !p.is_kernel_thread) {
        let class = classes.get(&p.pid).copied().unwrap_or(ProcessClass::Exempt);
        let is_background = class == ProcessClass::Other
            || (class != ProcessClass::Vip && is_container_cgroup(&p.cgroup));
        let set = if is_background {
            &mut background
        } else {
            &mut foreground
        };
        set.extend(steerable_nodes(&p.cgroup));
    }
    let only_background = &background - &foreground;
    only_background
        .iter()
        .filter(|cg| {
            cg.rsplit_once('/')
                .is_none_or(|(parent, _)| !only_background.contains(parent))
        })
        .cloned()
        .collect()
}

/// CPU bandwidth of a `cpu.max` value in thousandths of a CPU (`None` = unlimited).
fn max_millicpus(max: &str) -> Option<u64> {
    let mut fields = max.split_whitespace();
    let quota: u64 = fields.next()?.parse().ok()?;
    let period: u64 = fields.next().and_then(|v| v.parse().ok()).unwrap_or(100_000);
    Some(quota.saturating_mul(1000) / period.max(1))
}

/// `cpu.max` for a background cgroup, never looser than the limit it already had.
fn background_max(original: &str, budget_millicpus: Option<u64>) -> String {
    match (budget_millicpus, max_millicpus(original)) {
        (None, _) => original.to_string(),
        (Some(budget), Some(own)) if own <= budget => original.to_string(),
        (Some(budget), _) => format!("{} {QUOTA_PERIOD_US}", budget * QUOTA_PERIOD_US / 1000),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Original {
    weight: u32,
    max: String,
}

/// Applies the background weight and budget and remembers the original values. The state is
/// mirrored to `/run` to survive a crash.
#[derive(Debug)]
pub struct CgroupSteering {
    root: PathBuf,
    state_path: PathBuf,
    managed: BTreeMap<String, Original>,
}

impl CgroupSteering {
    pub fn load() -> Self {
        Self::with_paths(CGROUP_ROOT.into(), STATE_PATH.into())
    }

    fn with_paths(root: PathBuf, state_path: PathBuf) -> Self {
        let managed = fs::read_to_string(&state_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                let weight = fields.next()?.parse().ok()?;
                let path = fields.next()?.to_string();
                // Older versions stored no `cpu.max` because they never changed it.
                let max = fields.next().unwrap_or(DEFAULT_MAX).to_string();
                Some((path, Original { weight, max }))
            })
            .collect();
        Self {
            root,
            state_path,
            managed,
        }
    }

    fn dir(&self, cgroup: &str) -> PathBuf {
        self.root.join(cgroup.trim_start_matches('/'))
    }

    /// Returns the number of cgroups changed. Foreground cgroups are released first.
    /// `budget_millicpus` limits each background cgroup (`None` = weight only).
    pub fn apply(&mut self, desired: &BTreeSet<String>, budget_millicpus: Option<u64>) -> usize {
        let before = self.managed.clone();
        let release: Vec<String> = self
            .managed
            .keys()
            .filter(|cg| !desired.contains(*cg))
            .cloned()
            .collect();
        let mut changed = 0;
        for cg in release {
            let dir = self.dir(&cg);
            let original = &self.managed[&cg];
            if !dir.join("cpu.weight").exists() || set_cpu(&dir, original.weight, &original.max) {
                self.managed.remove(&cg);
                changed += 1;
            }
        }
        for cg in desired {
            let dir = self.dir(cg);
            let (Some(weight), Some(max)) = (
                read_u32(&dir.join("cpu.weight")),
                read_trimmed(&dir.join("cpu.max")),
            ) else {
                continue;
            };
            let original = self.managed.get(cg).cloned().unwrap_or_else(|| Original {
                // `cpu.idle` cgroups report weight 0, which cannot be written back.
                weight: if weight == 0 { DEFAULT_WEIGHT } else { weight },
                max: max.clone(),
            });
            let want_weight = original.weight.min(BACKGROUND_WEIGHT);
            let want_max = background_max(&original.max, budget_millicpus);
            // Compare live values so limits rewritten by systemd are applied again.
            if weight != want_weight || max != want_max {
                if !set_cpu(&dir, want_weight, &want_max) {
                    continue;
                }
                changed += 1;
            }
            self.managed.insert(cg.clone(), original);
        }
        if self.managed != before {
            self.save();
        }
        changed
    }

    pub fn restore_all(&mut self) {
        self.apply(&BTreeSet::new(), None);
    }

    fn save(&self) {
        let body: String = self
            .managed
            .iter()
            .map(|(path, o)| format!("{}\t{path}\t{}\n", o.weight, o.max))
            .collect();
        if let Err(e) = fs::write(&self.state_path, body) {
            eprintln!("lapmode: failed to save cgroup state: {e}");
        }
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    Some(fs::read_to_string(path).ok()?.trim().to_string())
}

fn read_u32(path: &Path) -> Option<u32> {
    read_trimmed(path)?.parse().ok()
}

fn set_cpu(dir: &Path, weight: u32, max: &str) -> bool {
    // A cgroup left `cpu.idle` by an older version rejects weight writes.
    if read_u32(&dir.join("cpu.idle")) == Some(1) && fs::write(dir.join("cpu.idle"), "0").is_err() {
        return false;
    }
    fs::write(dir.join("cpu.weight"), weight.to_string()).is_ok()
        && fs::write(dir.join("cpu.max"), max).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UM: &str = "/user.slice/user-1000.slice/user@1000.service";

    fn proc(pid: i32, rel: &str) -> ProcessSnapshot {
        ProcessSnapshot {
            pid,
            ppid: 1,
            pgrp: pid,
            tty_nr: 0,
            tpgid: -1,
            starttime: 1,
            num_threads: 1,
            cpu_ticks: 0,
            comm: "x".into(),
            exe_name: None,
            cgroup: format!("0::{UM}/{rel}"),
            is_kernel_thread: false,
        }
    }

    fn background(items: &[(&str, ProcessClass)]) -> Vec<String> {
        let procs: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, (rel, _))| proc(i as i32 + 10, rel))
            .collect();
        let classes = items
            .iter()
            .enumerate()
            .map(|(i, (_, class))| (i as i32 + 10, *class))
            .collect();
        background_cgroups(&procs, &classes)
            .into_iter()
            .map(|p| p.strip_prefix(&format!("{UM}/")).unwrap().to_string())
            .collect()
    }

    #[test]
    fn background_slice_is_limited_as_a_whole() {
        use ProcessClass::*;
        assert_eq!(
            background(&[
                ("app.slice/app-term.slice/a.scope", Other),
                ("app.slice/app-term.slice/b.scope", Other),
                ("app.slice/app-focused.scope", Vip),
            ]),
            ["app.slice/app-term.slice"]
        );
    }

    #[test]
    fn foreground_unit_keeps_its_ancestors_runnable() {
        use ProcessClass::*;
        assert_eq!(
            background(&[
                ("app.slice/app-term.slice/a.scope", Vip),
                ("app.slice/app-term.slice/a.scope", Other),
                ("app.slice/app-term.slice/b.scope", Other),
            ]),
            ["app.slice/app-term.slice/b.scope"]
        );
    }

    #[test]
    fn drm_clients_exempt_and_session_units_are_never_limited() {
        use ProcessClass::*;
        assert!(
            background(&[
                ("app.slice/app-chat.scope", BackgroundDrm),
                ("app.slice/dbus.service", Exempt),
                ("session.slice/helper.service", Other),
                ("init.scope", Other),
            ])
            .is_empty()
        );
    }

    #[test]
    fn containers_are_background_unless_boosted_and_stop_at_the_unit() {
        use ProcessClass::*;
        assert_eq!(
            background(&[("user.slice/libpod-1.scope/container", Exempt)]),
            ["user.slice"]
        );
        assert!(background(&[("user.slice/libpod-1.scope/container", Vip)]).is_empty());
    }

    #[test]
    fn processes_outside_a_user_manager_are_ignored() {
        assert!(steerable_nodes("0::/system.slice/foo.service").is_empty());
        assert!(steerable_nodes("0::/user.slice/user-1000.slice/session-2.scope").is_empty());
    }

    #[test]
    fn budget_never_loosens_an_existing_limit() {
        assert_eq!(background_max("max 100000", Some(2000)), "20000 10000");
        assert_eq!(background_max("400000 100000", Some(2000)), "20000 10000");
        assert_eq!(background_max("100000 100000", Some(2000)), "100000 100000");
        assert_eq!(background_max("max 100000", None), "max 100000");
    }

    #[test]
    fn steering_limits_reapplies_and_restores_across_restart() {
        let base = std::env::temp_dir().join(format!("lapmode-cgroup-{}", std::process::id()));
        let state = base.join("state.tsv");
        for (name, idle, weight, max) in [
            ("build", "0", "100", "max 100000"),
            ("light", "0", "5", "100000 100000"),
            ("old", "1", "0", "max 100000"),
        ] {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cpu.idle"), idle).unwrap();
            fs::write(dir.join("cpu.weight"), weight).unwrap();
            fs::write(dir.join("cpu.max"), max).unwrap();
        }
        // State written by a version that used `cpu.idle`.
        fs::write(&state, "300\t/old\n").unwrap();
        let get = |f: &str| read_trimmed(&base.join(f)).unwrap();
        let desired: BTreeSet<String> = ["/build", "/light", "/gone"].map(String::from).into();

        let mut first = CgroupSteering::with_paths(base.clone(), state.clone());
        assert_eq!(first.apply(&desired, Some(2000)), 2);
        assert_eq!((get("old/cpu.idle"), get("old/cpu.weight")), ("0".into(), "300".into()));
        assert_eq!((get("build/cpu.weight"), get("build/cpu.max")), ("20".into(), "20000 10000".into()));
        assert_eq!((get("light/cpu.weight"), get("light/cpu.max")), ("5".into(), "100000 100000".into()));
        assert_eq!(first.apply(&desired, Some(2000)), 0);

        // systemd rewrites limits on daemon-reload.
        fs::write(base.join("build/cpu.max"), "max 100000").unwrap();
        assert_eq!(first.apply(&desired, Some(2000)), 1);
        // A profile switch only changes the budget.
        assert_eq!(first.apply(&desired, Some(6000)), 1);
        assert_eq!(get("build/cpu.max"), "60000 10000");

        let mut second = CgroupSteering::with_paths(base.clone(), state);
        second.restore_all();
        assert_eq!((get("build/cpu.weight"), get("build/cpu.max")), ("100".into(), "max 100000".into()));
        fs::remove_dir_all(base).unwrap();
    }
}

//! Cgroup-level CPU steering.
//!
//! `nice` only orders tasks inside one cgroup. systemd puts every app, terminal pane, and
//! container in its own cgroup, so a `nice 19` build still competes on equal terms with the
//! focused app. Marking background-only cgroups `cpu.idle=1` lets any foreground wakeup
//! preempt them immediately, while they still use all otherwise idle CPU time.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::policy::{ProcessClass, ProcessSnapshot, is_container_cgroup};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const STATE_PATH: &str = "/run/lapmode/cgroup-idle.tsv";
const DEFAULT_WEIGHT: u32 = 100;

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

/// Cgroups whose processes are all background work. Units holding a VIP, exempt, or DRM client
/// process keep their normal weight (DRM clients share locks with the compositor). Containers
/// are always background unless explicitly boosted, whatever their processes are called.
pub fn desired_idle_cgroups(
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
    &background - &foreground
}

/// Applies `cpu.idle` and remembers the original `cpu.weight`, which the kernel resets to the
/// default when `cpu.idle` is cleared. The state is mirrored to `/run` to survive a crash.
#[derive(Debug)]
pub struct CgroupIdleSteering {
    root: PathBuf,
    state_path: PathBuf,
    managed: BTreeMap<String, u32>,
}

impl CgroupIdleSteering {
    pub fn load() -> Self {
        Self::with_paths(CGROUP_ROOT.into(), STATE_PATH.into())
    }

    fn with_paths(root: PathBuf, state_path: PathBuf) -> Self {
        let managed = fs::read_to_string(&state_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (weight, path) = line.split_once('\t')?;
                Some((path.to_string(), weight.parse().ok()?))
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
    pub fn apply(&mut self, desired: &BTreeSet<String>) -> usize {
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
            let weight = self.managed[&cg];
            if !dir.join("cpu.idle").exists() || release_idle(&dir, weight) {
                self.managed.remove(&cg);
                changed += 1;
            }
        }
        for cg in desired {
            let dir = self.dir(cg);
            // Already idle: either managed by us or set by someone else. Leave it alone.
            if read_u32(&dir.join("cpu.idle")) != Some(0) {
                continue;
            }
            let weight = read_u32(&dir.join("cpu.weight")).unwrap_or(DEFAULT_WEIGHT);
            if fs::write(dir.join("cpu.idle"), "1").is_ok() {
                self.managed.insert(cg.clone(), weight);
                changed += 1;
            }
        }
        if self.managed != before {
            self.save();
        }
        changed
    }

    pub fn restore_all(&mut self) {
        self.apply(&BTreeSet::new());
    }

    fn save(&self) {
        let body: String = self
            .managed
            .iter()
            .map(|(path, weight)| format!("{weight}\t{path}\n"))
            .collect();
        if let Err(e) = fs::write(&self.state_path, body) {
            eprintln!("lapmode: failed to save cgroup idle state: {e}");
        }
    }
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn release_idle(dir: &Path, weight: u32) -> bool {
    fs::write(dir.join("cpu.idle"), "0").is_ok()
        && fs::write(dir.join("cpu.weight"), weight.to_string()).is_ok()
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

    fn idle(items: &[(&str, ProcessClass)]) -> Vec<String> {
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
        desired_idle_cgroups(&procs, &classes)
            .into_iter()
            .map(|p| p.strip_prefix(&format!("{UM}/")).unwrap().to_string())
            .collect()
    }

    #[test]
    fn background_slice_is_idle_as_a_whole() {
        use ProcessClass::*;
        assert_eq!(
            idle(&[
                ("app.slice/app-term.slice/a.scope", Other),
                ("app.slice/app-term.slice/b.scope", Other),
                ("app.slice/app-focused.scope", Vip),
            ]),
            [
                "app.slice/app-term.slice",
                "app.slice/app-term.slice/a.scope",
                "app.slice/app-term.slice/b.scope"
            ]
        );
    }

    #[test]
    fn foreground_unit_keeps_its_ancestors_runnable() {
        use ProcessClass::*;
        assert_eq!(
            idle(&[
                ("app.slice/app-term.slice/a.scope", Vip),
                ("app.slice/app-term.slice/a.scope", Other),
                ("app.slice/app-term.slice/b.scope", Other),
            ]),
            ["app.slice/app-term.slice/b.scope"]
        );
    }

    #[test]
    fn drm_clients_exempt_and_session_units_are_never_idle() {
        use ProcessClass::*;
        assert!(
            idle(&[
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
            idle(&[("user.slice/libpod-1.scope/container", Exempt)]),
            ["user.slice", "user.slice/libpod-1.scope"]
        );
        assert!(idle(&[("user.slice/libpod-1.scope/container", Vip)]).is_empty());
    }

    #[test]
    fn processes_outside_a_user_manager_are_ignored() {
        assert!(steerable_nodes("0::/system.slice/foo.service").is_empty());
        assert!(steerable_nodes("0::/user.slice/user-1000.slice/session-2.scope").is_empty());
    }

    #[test]
    fn steering_restores_weight_across_restart_and_skips_foreign_idle() {
        let base = std::env::temp_dir().join(format!("lapmode-cgroup-{}", std::process::id()));
        let state = base.join("state.tsv");
        for (name, idle, weight) in [("mine", "0", "20"), ("foreign", "1", "0")] {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cpu.idle"), idle).unwrap();
            fs::write(dir.join("cpu.weight"), weight).unwrap();
        }
        let desired: BTreeSet<String> = ["/mine", "/foreign", "/gone"].map(String::from).into();
        let mut first = CgroupIdleSteering::with_paths(base.clone(), state.clone());
        assert_eq!(first.apply(&desired), 1);
        assert_eq!(first.apply(&desired), 0);
        assert_eq!(read_u32(&base.join("mine/cpu.idle")), Some(1));

        // The kernel drops the weight while a cgroup is idle; a restarted daemon restores it.
        fs::write(base.join("mine/cpu.weight"), "0").unwrap();
        let mut second = CgroupIdleSteering::with_paths(base.clone(), state);
        second.restore_all();
        assert_eq!(read_u32(&base.join("mine/cpu.idle")), Some(0));
        assert_eq!(read_u32(&base.join("mine/cpu.weight")), Some(20));
        assert_eq!(read_u32(&base.join("foreign/cpu.idle")), Some(1));
        fs::remove_dir_all(base).unwrap();
    }
}

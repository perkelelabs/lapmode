//! Sustained CPU package power limit (RAPL PL1).
//!
//! `intel_pstate` in active mode ignores uclamp when it picks frequencies, so background builds
//! run P-cores at turbo for as long as they last. PL1 averages over a window of about 28 s: short
//! bursts still get full turbo, while hours of builds are held at a power the laptop can cool.
//!
//! The original limit is mirrored to `/run` so that it survives a daemon crash.

use std::fs;
use std::path::PathBuf;

const RAPL_DIR: &str = "/sys/class/powercap/intel-rapl:0";
const STATE_PATH: &str = "/run/lapmode/power-limit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Saved {
    original_uw: u64,
    applied_uw: u64,
}

pub struct PackagePowerLimit {
    limit_path: PathBuf,
    state_path: PathBuf,
    saved: Option<Saved>,
}

/// Next limit to write (if any) and the state to remember. `limit_w` 0 means no limit from us.
fn plan(current_uw: u64, limit_w: u32, saved: Option<Saved>) -> (Option<u64>, Option<Saved>) {
    // A value we did not write comes from the firmware or the user and is the new original.
    let ours = saved.filter(|s| s.applied_uw == current_uw);
    let original_uw = ours.map_or(current_uw, |s| s.original_uw);
    let target_uw = match u64::from(limit_w) * 1_000_000 {
        0 => original_uw,
        limit => limit.min(original_uw),
    };
    let saved = (target_uw != original_uw).then_some(Saved {
        original_uw,
        applied_uw: target_uw,
    });
    ((target_uw != current_uw).then_some(target_uw), saved)
}

impl PackagePowerLimit {
    pub fn new() -> Self {
        Self::with_paths(
            PathBuf::from(RAPL_DIR).join("constraint_0_power_limit_uw"),
            STATE_PATH.into(),
        )
    }

    fn with_paths(limit_path: PathBuf, state_path: PathBuf) -> Self {
        let saved = fs::read_to_string(&state_path).ok().and_then(|s| {
            let mut fields = s.split_whitespace().map(|f| f.parse().ok());
            Some(Saved {
                original_uw: fields.next()??,
                applied_uw: fields.next()??,
            })
        });
        Self {
            limit_path,
            state_path,
            saved,
        }
    }

    /// Apply `limit_w`, or restore the original with 0. Returns true if the limit was written.
    pub fn apply(&mut self, limit_w: u32) -> bool {
        let Some(current_uw) = fs::read_to_string(&self.limit_path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        else {
            return false;
        };
        let (write, saved) = plan(current_uw, limit_w, self.saved);
        // Record the original before lowering the limit, and forget it only after restoring.
        if let Some(s) = saved
            && self.saved != saved
        {
            let _ = fs::write(&self.state_path, format!("{} {}\n", s.original_uw, s.applied_uw));
        }
        if let Some(uw) = write
            && let Err(e) = fs::write(&self.limit_path, uw.to_string())
        {
            eprintln!("lapmode: failed to set package power limit to {uw} uW: {e}");
            return false;
        }
        if saved.is_none() && self.saved.is_some() {
            let _ = fs::remove_file(&self.state_path);
        }
        self.saved = saved;
        write.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u64 = 1_000_000;

    #[test]
    fn limit_is_lowered_kept_and_restored() {
        let ours = Some(Saved { original_uw: 55 * W, applied_uw: 15 * W });
        assert_eq!(plan(55 * W, 15, None), (Some(15 * W), ours));
        assert_eq!(plan(15 * W, 15, ours), (None, ours));
        assert_eq!(plan(15 * W, 0, ours), (Some(55 * W), None));
        assert_eq!(plan(55 * W, 0, None), (None, None));
    }

    #[test]
    fn firmware_changes_become_the_new_original() {
        let ours = Some(Saved { original_uw: 55 * W, applied_uw: 15 * W });
        let updated = Some(Saved { original_uw: 40 * W, applied_uw: 15 * W });
        assert_eq!(plan(40 * W, 15, ours), (Some(15 * W), updated));
        assert_eq!(plan(40 * W, 0, ours), (None, None));
        // Never raise a limit that is already lower than ours.
        assert_eq!(plan(13 * W, 15, None), (None, None));
    }

    #[test]
    fn original_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("lapmode-pl1-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (limit, state) = (dir.join("limit"), dir.join("state"));
        fs::write(&limit, "55000000\n").unwrap();
        assert!(PackagePowerLimit::with_paths(limit.clone(), state.clone()).apply(15));
        assert_eq!(fs::read_to_string(&limit).unwrap(), "15000000");
        let mut restarted = PackagePowerLimit::with_paths(limit.clone(), state.clone());
        assert!(!restarted.apply(15));
        assert!(restarted.apply(0));
        assert_eq!(fs::read_to_string(&limit).unwrap(), "55000000");
        assert!(!state.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}

# lapmode

**Fast foreground. Cool lap. Long battery.**

Zero-config **Focus-Follows-Power** hybrid CPU steering for Linux laptops (`tuned-ppd` + P/E core isolation + `uclamp` + per-core HWP/EPP).

Built by **Perkele Labs** (`github.com/perkelelabs/lapmode`).

## Why lapmode?

Standard Linux power modes are blunt global switches:

- **Stock Power Saver** kills turbo globally and makes your active window feel sluggish, while leaving a permanent leaf icon in your top bar.
- **Stock Balanced** lets every background tab, container, shell, and updater wake up your P-cores and L3 cache, draining your battery and roasting your lap.

## How lapmode works

1. **Focus-Follows-Power (zero UI, zero manual lists):**
   - An invisible, event-driven GNOME Shell focus bridge (or any Wayland compositor hook) tells `lapmode` which window has focus in under 1 ms.
   - **Whichever app you are interacting with** automatically gets your **P-cores + full 4.5 GHz turbo** (`uclamp 768..1024`, `nice -5`) so typing, scrolling, and clicking feel instant, no matter the app.
   - **Focused terminals (active PTY only):** When a terminal emulator (`pytty`, `ghostty`, `alacritty`, `kitty`, `ptyxis`, `konsole`, `foot`, etc.) has focus, `lapmode` boosts the terminal UI, its host PTY helper, and **only the exact foreground process group on the PTY you are actively typing in** (via Linux `devpts` `atime` + `tpgid`). PyTTY tabs held by `tyttyy` work the same way, and a newly opened tab is boosted for `startup_boost_secs`. Inactive panes (`btop`, `ping`, idle shells) and container builds (`libpod`/`docker`) stay in the background budget.
   - **Everything in the background** (including your 28 idle browser tabs once you switch away, after a 3-second grace window) shares a **small CPU budget** at low clocks (`uclamp 0..256`, `nice +15`) so your laptop stays cool in your lap.

   - **Background cgroups get a CPU budget:** `nice` only orders tasks inside one cgroup, and systemd gives every app, terminal pane, and container its own. `lapmode` therefore gives cgroups that contain only background work a low `cpu.weight` and a `cpu.max` budget (`other_cpu_budget_pct`: 25% of the machine on battery, 50% on AC, 75% in Performance). The budget applies to each topmost background cgroup separately. Cgroups with a focused, exempt, or GPU-using process are not limited, and original values are restored on exit.
   - **Builds pay for memory pressure, not your desktop:** `lapmode` keeps 1.5 GiB of memory free (`background_reclaim_free_mb`) by reclaiming from background cgroups through `memory.reclaim`, page cache first. While memory is short, it also caps their growth with `memory.high`, which slows the growing process down but never kills it. The cap is lifted when you focus the app. A build that immediately reads its evicted memory back is left alone for 10 to 160 seconds and given room to grow, so reclaim does not waste CPU and battery on memory that is in use. Without all this, the kernel reclaims from everything, including the focused app and GPU buffers, and the compositor freezes while they are restored.
   - **No priority inversion:** background work is not packed onto a few cores or run as `cpu.idle`. It shares kernel locks (btrfs, DRM) with the focused app, and a starved lock holder stalls whatever you are typing in. `cpu.max` pauses tasks only outside the kernel, where they hold no such locks.
   - **Long builds stay cool on AC:** Balanced on AC holds the CPU package at 15 W on average over about 28 s (`package_power_limit_w`, RAPL PL1). Short bursts still get full turbo. Performance, `lapmode turbo`, and `lapmode --full` lift the limit.
   - **Firmware power drops are corrected:** if the firmware lowers ACPI `platform_profile` below what the active mode expects (which can cap the package at 13 W in Performance), `lapmode` restores it. A profile left stuck at `performance` outside Performance mode is corrected the same way.

2. **Three native GNOME Power Modes that finally make sense:**
   - **Balanced *(default, clean top bar with no icon)* = Daily Driver:** Focused window gets full P-core turbo; background shares 25% of the CPU time with full `powersave` battery tweaks on battery.
   - **Balanced Idle *(automatic after 10 s hands-off)*:** When no keyboard/mouse input arrives (and no heavy media/GPU render or `always_vip` app is active), `lapmode` parks even the desktop compositor on LP-E (`uclamp_min=0`, `turbo=off`, `epp=power`) so P-cores and L3 sleep in deep C10, and on battery throttles background work to `e-1 @ 1000 MHz`. First keypress or pointer touch wakes P-cores immediately via evdev.
   - **Power Saver *(leaf icon)* = Ultra Eco / Long Flight:** Turbo disabled globally (`boost=0`), built-in display temporarily downclocked to 60 Hz, and keyboard backlight automatically turned off (restored on exit); focused app still gets P-core preference (non-turbo) while background shares 25% of the CPU time.
   - **Performance *(gauge icon)* = Full Send:** All cores uncapped, full turbo, `performance` EPP; focused apps and compositor keep P-core priority (`uclamp_min=768`, `nice=-5`) while background work gets 75% of the CPU time at `nice=+19`.

3. **One-prefix full speed for builds & AI agents (zero `sudo`):**
   ```bash
   # Prefix any command to run it at full speed, then drop back automatically
   lapmode -- make build
   lapmode -- cargo build --release
   lapmode -- podman build -t myapp .       # auto-uses all-core lease for containers
   lapmode --full -- ./heavy-job.sh         # explicit scoped all-core Full Send

   # Prioritize something that is already running, with its children
   lapmode boost 12345                      # by PID, until it exits
   lapmode boost cargo --for 30m            # by exact process name, for a limited time
   lapmode boost                            # list
   lapmode boost off cargo                  # stop (without a name: stop all)

   # Temporary timed Full Send (auto-reverts when timer expires)
   lapmode turbo 5m
   lapmode turbo off

   # Switch or toggle profiles directly (balanced <-> performance)
   lapmode toggle
   lapmode profile performance

   # Live inspection, colorful monitor, interactive VIP picker & energy monitor
   lapmode monitor
   lapmode energy
   lapmode vip
   lapmode status
   lapmode check
   ```

   A boosted process is treated like the focused app: P-cores, higher priority, and no background CPU budget or memory cap on its cgroup. It also keeps the laptop out of Balanced Idle, so use `--for` with processes that never exit. A name matches only processes that are running now; use `lapmode vip add <app>` to cover future ones. In a container, boost the process inside it, not `podman`.

4. **Built-in Energy Monitor (`lapmode energy`):**
   - Reads battery sysfs + root-only Intel/AMD **RAPL** counters (`core`, `uncore`/iGPU, `dram`) plus `/proc/<pid>/stat` CPU time with zero extra `/proc` reads.
   - Gives smoothed **battery time-remaining estimates** (5-minute average, session pace since unplug, and projected full-charge life) so estimates do not jump wildly on short spikes.
   - Breaks down **per-app mWh & average Watts** weighted by P-core vs LP-E lane, plus a 12-hour power sparkline persisted in `/var/lib/lapmode/history.tsv`.

## Compositor Focus Hooks

- **GNOME Wayland (46-51):** Bundled invisible focus bridge (`gnome-extension/lapmode@perkelelabs.github.io`), installed automatically by `install.sh`. Zero icons, zero menus, purely event-driven on `notify::focus-window`.
- **Sway / Hyprland / KDE / custom:** Call `lapmode focus <pid> [app_id]` from your focus hook, or write `FOCUS <pid> <app_id>\n` to `/run/lapmode/control.sock`.
- **Multi-VT Focus-Follows-Power & Gaming VTs (`performance_vts`):** `lapmode` watches `/sys/class/tty/tty0/active` via `POLLPRI` (`<1 ms`). Switching to any non-GNOME VT (for example `bareland` on VT3, `kmscon` on VT4-8, `getty` on VT9, or `gamescope` / Steam Deck on VT10) automatically boosts all processes on the foreground VT to P-cores while demoting hidden GNOME windows and inactive VTs to LP-E. Set `performance_vts = ["tty10"]` (or `["*"]` for all non-GNOME VTs) under `[rules]` in `/etc/lapmode/config.toml` to also escalate to full Performance mode (all cores uncapped, `performance` EPP, ACPI `platform_profile=performance`) while displayed, reverting immediately when switching away.
- **ThinkPad F8 / Hardware Mode Hotkey (`platform_profile_hotkey`):** `lapmode` listens for the key press itself on the kernel's `acpi_event` netlink group, so firmware, AC, and TuneD changes to `/sys/firmware/acpi/platform_profile` never switch the profile. Only if that group is unavailable does it infer presses from `platform_profile` changes. Pressing ThinkPad F8 / Mode (`thinkpad_acpi` `0x131f`/`0x1401`) toggles `balanced <-> performance` (default `"toggle"`, or `"sync"` / `"off"` under `[general]` in `/etc/lapmode/config.toml`) and triggers a native GNOME OSD notification.
- **No focus bridge yet?** Falls back automatically to `fallback_vip` (`firefox`, `telegram`, `slack`) until the first `FOCUS` event arrives.

## Build (Podman / Docker)

```bash
podman build -t lapmode-builder -f Containerfile .
podman run --rm \
  -v "$PWD:/src:Z" \
  -v lapmode-cargo-home:/root/.cargo \
  -v lapmode-target:/target \
  -e CARGO_HOME=/root/.cargo \
  -e CARGO_TARGET_DIR=/target \
  -w /src \
  lapmode-builder \
  bash -c 'cargo test && cargo build --release'
```

Or build with a local Rust toolchain:

```bash
cargo test
cargo build --release
```

## Install / Uninstall (Fedora / tuned-ppd)

```bash
sudo ./install.sh /path/to/lapmode
sudo ./uninstall.sh
```

## Overview Deck

See [docs/perkele-labs-lapmode.pdf](docs/perkele-labs-lapmode.pdf) for the 6-slide product overview and real ThinkPad X1 Carbon Gen 14 telemetry.

## License

MIT

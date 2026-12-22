import {
    GRAPH_LEN,
    computePanelDisplay,
    formatDurationShort,
    makeCpuBar,
    makeSpark,
    pickEcoDisplayMode,
    pickManualDisplayMode,
    planDisplayRefreshTransition,
    planEcoDisplayTransition,
    resolveGraphSeries,
    resolveTargetRefreshHz,
} from '../gnome-extension/lapmode@perkelelabs.github.io/format.js';

function assert(cond, msg) {
    if (!cond)
        throw new Error(`ASSERTION FAILED: ${msg}`);
}

function assertEq(actual, expected, msg) {
    if (actual !== expected)
        throw new Error(`ASSERTION FAILED (${msg}): expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
}

// 1. Battery discharging normal -> ETA + watts
{
    const d = computePanelDisplay({
        effective_profile: 'balanced',
        bat_present: true,
        bat_status: 'Discharging',
        bat_pct: 64,
        bat_now_mw: 6800,
        avg5_mw: 7100,
        bat_eta_secs: 15120, // 4h 12m
    });
    assertEq(d.iconName, 'power-profile-balanced-symbolic', 'balanced icon');
    assertEq(d.barText, '4h 12m · 6.8W', 'discharging bar text');
    assertEq(d.tint, '', 'normal tint under 11W');
    assertEq(d.graphLabel, 'Power ', 'battery power graph label');
    assert(Math.abs(d.graphW - 6.8) < 0.01, 'discharging graphW');
}

// 2. Charging -> +watts + time to full + green tint
{
    const d = computePanelDisplay({
        effective_profile: 'balanced',
        on_ac: true,
        bat_present: true,
        bat_status: 'Charging',
        bat_pct: 14,
        bat_now_mw: 39500,
        bat_eta_secs: 4560, // 1h 16m
    });
    assertEq(d.barText, '+39.5W · 1h 16m', 'charging bar text');
    assertEq(d.tint, 'lapmode-label-charging', 'charging tint');
    assert(d.batLine.includes('+39.5W') && d.batLine.includes('~1h 16m to full'), 'charging batLine');
}

// 2b. Charging with known charger wattage -> +charge/chargerW
{
    const d = computePanelDisplay({
        effective_profile: 'balanced',
        on_ac: true,
        bat_present: true,
        bat_status: 'Charging',
        bat_pct: 14,
        bat_now_mw: 33400,
        bat_eta_secs: 6060, // 1h 41m
        charger_max_mw: 65000,
    });
    assertEq(d.barText, '+33.4/65W · 1h 41m', 'charging with charger wattage bar text');
    assert(d.batLine.includes('+33.4/65W') && d.batLine.includes('~1h 41m to full'), 'charging with charger wattage batLine');

    const dIdleChg = computePanelDisplay({
        effective_profile: 'balanced',
        on_ac: true,
        bat_present: true,
        bat_status: 'Charging',
        bat_pct: 99,
        bat_now_mw: 0,
        bat_eta_secs: 0,
        charger_max_mw: 65000,
    });
    assertEq(dIdleChg.barText, 'AC 65W', 'charging at 0W with known charger shows AC 65W');
}

// 2c. Discharging with a weak charger connected -> -drain/chargerW
{
    const dWeak = computePanelDisplay({
        effective_profile: 'power-saver',
        on_ac: false,
        bat_present: true,
        bat_status: 'Discharging',
        bat_pct: 16,
        bat_now_mw: 11900,
        avg5_mw: 13600,
        bat_eta_secs: 2460, // 41m
        charger_max_mw: 7500,
    });
    assertEq(dWeak.barText, '-11.9/7.5W · 41m', 'discharging with 7.5W charger bar text');
    assertEq(dWeak.tint, 'lapmode-label-warm', 'discharging with weak charger keeps discharging tint');
    assert(
        dWeak.batLine.includes('7.5W charger') && dWeak.batLine.includes('~41m left'),
        'discharging with weak charger batLine'
    );

    const d20w = computePanelDisplay({
        effective_profile: 'performance',
        on_ac: false,
        bat_present: true,
        bat_status: 'Discharging',
        bat_pct: 40,
        bat_now_mw: 10200,
        avg5_mw: 10200,
        bat_eta_secs: 7200, // 2h 0m
        charger_max_mw: 20000,
    });
    assertEq(d20w.barText, '-10.2/20W · 2h 0m', 'discharging with 20W charger bar text');

    const dSub5w = computePanelDisplay({
        effective_profile: 'balanced',
        on_ac: false,
        bat_present: true,
        bat_status: 'Discharging',
        bat_pct: 50,
        bat_now_mw: 8000,
        avg5_mw: 8000,
        bat_eta_secs: 3600, // 1h 0m
        charger_max_mw: 2500,
    });
    assertEq(dSub5w.barText, '-8.0/2.5W · 1h 0m', 'discharging with sub-5W 2.5W charger bar text');
}

// 3. REGRESSION TEST: ThinkPad 80% charge threshold ("AC (Not charging)", bat_now_mw = 0)
// Must NEVER be empty and must show live RAPL pkg_now_mw!
{
    const d = computePanelDisplay({
        effective_profile: 'balanced',
        on_ac: true,
        bat_present: true,
        bat_status: 'AC (Not charging)',
        bat_pct: 79,
        bat_now_mw: 0,
        pkg_mw: 4800,
        pkg_now_mw: 6200,
        charger_max_mw: 65000,
    });
    assertEq(d.barText, 'AC 65W · 6.2W', 'AC hold with known charger shows AC 65W and live RAPL pkg watts');
    assertEq(d.graphLabel, 'CPU W ', 'AC hold switches graph label to CPU W');
    assert(Math.abs(d.graphW - 6.2) < 0.01, 'AC hold graphW uses live pkg_now_mw');
    assert(d.batLine.includes('65W') && d.batLine.includes('CPU Pkg 6.2W'), 'AC hold batLine shows charger wattage and CPU Pkg');

    const dNoCharger = computePanelDisplay({
        effective_profile: 'balanced',
        on_ac: true,
        bat_present: true,
        bat_status: 'AC (Not charging)',
        bat_pct: 79,
        bat_now_mw: 0,
        pkg_mw: 4800,
        pkg_now_mw: 6200,
        charger_max_mw: 0,
    });
    assertEq(dNoCharger.barText, 'AC · 6.2W', 'AC hold without charger wattage shows AC and live RAPL pkg watts');
}

// 4. Exhaustive matrix: barText & iconName are NEVER empty for ANY battery status or profile
for (const prof of ['power-saver', 'balanced', 'performance']) {
    for (const st of ['Discharging', 'Charging', 'Full', 'AC (Not charging)', 'Unknown', '']) {
        for (const present of [true, false]) {
            const d = computePanelDisplay({
                effective_profile: prof,
                bat_present: present,
                bat_status: st,
                bat_pct: 50,
                bat_now_mw: 0,
                pkg_now_mw: 0,
            });
            assert(d.barText.length > 0, `barText empty for prof=${prof} st=${st} present=${present}`);
            assert(d.iconName.includes('power-profile-'), `iconName missing for prof=${prof}`);
        }
    }
}

// 5. Full Send / Turbo adds bolt prefix and performance icon
{
    const d = computePanelDisplay({
        effective_profile: 'performance',
        on_ac: true,
        bat_present: true,
        bat_status: 'AC (Not charging)',
        bat_pct: 79,
        bat_now_mw: 0,
        pkg_now_mw: 18500,
        turbo_remaining_secs: 240,
    });
    assertEq(d.iconName, 'power-profile-performance-symbolic', 'perf icon');
    assertEq(d.barText, '⚡ AC · 18.5W', 'full send bolt prefix');
    assertEq(d.tint, 'lapmode-label-hot', 'perf hot tint');
}

// 6. Duration, CPU bar, and sparkline helpers
assertEq(formatDurationShort(0), null, '0s duration');
assertEq(formatDurationShort(45), null, '<1m duration');
assertEq(formatDurationShort(300), '5m', '5m duration');
assertEq(formatDurationShort(5400), '1h 30m', '1h 30m duration');
assertEq(makeCpuBar(0, 6), '░░░░░░', '0% cpu bar');
assertEq(makeCpuBar(100, 6), '██████', '100% cpu bar');
assertEq(makeCpuBar(50, 6), '███░░░', '50% cpu bar');
const sp = makeSpark([5.0, 10.0], 'W', 4);
assertEq(sp.bars, '▁█  ', 'spark padded');
assertEq(sp.range, '(5.0-10.0W)', 'spark range');
const spLive = makeSpark([5.0, 10.0], 'W', 4, 29.5);
assertEq(spLive.range, '(5.0-29.5W)', 'spark range includes live value');

// 7. Daemon-backed 10s-bucketed history resolution & slicing
{
    assertEq(GRAPH_LEN, 36, 'popover graph width is 36 bars (6m @ 10s)');
    const st = {
        bat_now_mw: 0,
        pkg_now_mw: 12000,
        hist_bat_dw: [70, 75],
        hist_pkg_dw: [25, 120, 180],
        hist_power_dw: [50, 62, 74, 88],
        hist_pkg_c: [45, 48, 52, 55],
        hist_skin_c: [38, 39, 40, 41],
    };
    const pPkg = resolveGraphSeries(st, [1.0], 'power', 2);
    assertEq(pPkg.length, 2, 'sliced to requested length');
    assert(Math.abs(pPkg[0] - 12.0) < 0.01 && Math.abs(pPkg[1] - 18.0) < 0.01, 'AC hold uses hist_pkg_dw without mixing bat');

    const stBat = {
        bat_now_mw: 8000,
        pkg_now_mw: 2500,
        hist_bat_dw: [70, 75],
        hist_pkg_dw: [25, 120, 180],
    };
    const pBat = resolveGraphSeries(stBat, [1.0], 'power', 4);
    assertEq(pBat.length, 2, 'battery mode selects hist_bat_dw');
    assert(Math.abs(pBat[0] - 7.0) < 0.01 && Math.abs(pBat[1] - 7.5) < 0.01, 'battery series scaled properly');

    const t = resolveGraphSeries(st, [99], 'pkg', 4);
    assertEq(t[0], 45, 'pkg history from daemon');
    assertEq(t[3], 55, 'pkg latest from daemon');

    // Fallback when talking to older daemon without hist_* fields
    const fb = resolveGraphSeries({}, [4.5, 5.5], 'power', 4);
    assertEq(fb.length, 2, 'fallback used when daemon has no hist_power_dw');
    assert(Math.abs(fb[1] - 5.5) < 0.01, 'fallback preserves local values');
}

// 8. Eco 60Hz display refresh rate planner & fallback
{
    assertEq(resolveTargetRefreshHz({base_profile: 'power-saver', target_refresh_hz: 60}), 60, 'explicit target_refresh_hz');
    assertEq(resolveTargetRefreshHz({base_profile: 'power-saver', target_refresh_hz: 0}), 0, 'explicit disable overrides');
    assertEq(resolveTargetRefreshHz({base_profile: 'power-saver'}), 60, 'legacy daemon fallback in power-saver');
    assertEq(resolveTargetRefreshHz({base_profile: 'balanced'}), 0, 'legacy daemon balanced=0');

    const edpModes120Vrr = [
        {id: '2880x1800@120.000', width: 2880, height: 1800, refreshRate: 120.0, isCurrent: false, refreshRateMode: null},
        {id: '2880x1800@120.000+vrr', width: 2880, height: 1800, refreshRate: 120.0, isCurrent: true, refreshRateMode: 'variable'},
        {id: '2880x1800@60.000', width: 2880, height: 1800, refreshRate: 60.0, isCurrent: false, refreshRateMode: null},
        {id: '2880x1800@60.000+vrr', width: 2880, height: 1800, refreshRate: 60.0, isCurrent: false, refreshRateMode: 'variable'},
        {id: '1920x1200@60.000', width: 1920, height: 1200, refreshRate: 60.0, isCurrent: false, refreshRateMode: null},
    ];

    const picked = pickEcoDisplayMode(edpModes120Vrr, '2880x1800@120.000+vrr', 60);
    assertEq(picked.prevModeId, '2880x1800@120.000+vrr', 'captures prev VRR mode');
    assertEq(picked.nextModeId, '2880x1800@60.000', 'prefers fixed 60Hz over 60Hz+vrr at same resolution');

    const stateMulti = {
        serial: 7,
        layoutMode: 1,
        supportsChangingLayoutMode: true,
        monitors: [
            {
                connector: 'eDP-1',
                isBuiltin: true,
                props: {colorMode: 0, rgbRange: 1},
                modes: edpModes120Vrr,
            },
            {
                connector: 'HDMI-1',
                isBuiltin: false,
                props: {colorMode: 0, rgbRange: 1},
                modes: [
                    {id: '3840x2160@59.997', width: 3840, height: 2160, refreshRate: 59.997, isCurrent: true, refreshRateMode: null},
                ],
            },
        ],
        logicalMonitors: [
            {x: 0, y: 519, scale: 1.6666666, transform: 0, isPrimary: false, monitors: [{connector: 'eDP-1'}]},
            {x: 1728, y: 0, scale: 1.25, transform: 0, isPrimary: true, monitors: [{connector: 'HDMI-1'}]},
        ],
    };

    const enterPlan = planEcoDisplayTransition(stateMulti, 60, {});
    assert(enterPlan.apply, 'enter Eco applies 60Hz');
    assertEq(enterPlan.activeEcoHz, 60, 'activeEcoHz is 60');
    assertEq(enterPlan.logicalConfigs.length, 2, 'preserves both logical monitors');
    assertEq(enterPlan.logicalConfigs[0].monitors[0].modeId, '2880x1800@60.000', 'eDP-1 switched to 60Hz');
    assertEq(enterPlan.logicalConfigs[0].monitors[0].options.colorMode, 0, 'preserves colorMode');
    assertEq(enterPlan.logicalConfigs[0].monitors[0].options.rgbRange, 1, 'preserves rgbRange');
    assertEq(enterPlan.logicalConfigs[1].monitors[0].modeId, '3840x2160@59.997', 'HDMI-1 untouched');
    assertEq(enterPlan.nextSaved['eDP-1'].prevModeId, '2880x1800@120.000+vrr', 'saved pre-Eco mode');

    // Simulate display now at 60Hz
    const at60 = JSON.parse(JSON.stringify(stateMulti));
    at60.monitors[0].modes[1].isCurrent = false;
    at60.monitors[0].modes[2].isCurrent = true;

    const steady = planEcoDisplayTransition(at60, 60, enterPlan.nextSaved);
    assert(!steady.apply, 'steady Eco at 60Hz is a no-op');
    assertEq(steady.activeEcoHz, 60, 'still reports 60Hz active');

    // Exit Eco -> restores 120+vrr
    const exitPlan = planEcoDisplayTransition(at60, 0, steady.nextSaved);
    assert(exitPlan.apply, 'exit Eco restores mode');
    assertEq(exitPlan.logicalConfigs[0].monitors[0].modeId, '2880x1800@120.000+vrr', 'restores 120+vrr');
    assertEq(Object.keys(exitPlan.nextSaved).length, 0, 'clears saved map on exit');

    // Manual override while in Eco (user picked 120Hz fixed) -> exit does not clobber manual mode
    const manual120 = JSON.parse(JSON.stringify(stateMulti));
    manual120.monitors[0].modes[0].isCurrent = true;
    manual120.monitors[0].modes[1].isCurrent = false;
    const exitManual = planEcoDisplayTransition(manual120, 0, enterPlan.nextSaved);
    assert(!exitManual.apply, 'does not clobber manual user mode change on Eco exit');
    assertEq(Object.keys(exitManual.nextSaved).length, 0, 'clears saved map even after manual override');
}

// 9. Manual 60Hz / 120Hz display override inside Eco and Auto restoration
{
    const edpModes = [
        {id: '2880x1800@120.000', width: 2880, height: 1800, refreshRate: 120.0, isCurrent: false, refreshRateMode: null},
        {id: '2880x1800@120.000+vrr', width: 2880, height: 1800, refreshRate: 120.0, isCurrent: false, refreshRateMode: 'variable'},
        {id: '2880x1800@60.000', width: 2880, height: 1800, refreshRate: 60.0, isCurrent: true, refreshRateMode: null},
        {id: '2880x1800@60.000+vrr', width: 2880, height: 1800, refreshRate: 60.0, isCurrent: false, refreshRateMode: 'variable'},
    ];
    const stateAt60 = {
        serial: 11,
        layoutMode: 1,
        supportsChangingLayoutMode: true,
        monitors: [
            {connector: 'eDP-1', isBuiltin: true, props: {colorMode: 0, rgbRange: 1}, modes: edpModes},
            {
                connector: 'HDMI-1',
                isBuiltin: false,
                props: {colorMode: 0, rgbRange: 1},
                modes: [{id: '3840x2160@59.997', width: 3840, height: 2160, refreshRate: 59.997, isCurrent: true}],
            },
        ],
        logicalMonitors: [
            {x: 0, y: 519, scale: 1.6666666, transform: 0, isPrimary: false, monitors: [{connector: 'eDP-1'}]},
            {x: 1728, y: 0, scale: 1.25, transform: 0, isPrimary: true, monitors: [{connector: 'HDMI-1'}]},
        ],
    };

    const savedFromEco = {'eDP-1': {prevModeId: '2880x1800@120.000+vrr', ecoModeId: '2880x1800@60.000'}};

    // Manual 120Hz inside Eco picks fixed 120.000, preserves original prevModeId (120+vrr) and HDMI-1
    const ov120 = planDisplayRefreshTransition(stateAt60, 60, 120, savedFromEco);
    assert(ov120.apply, 'manual 120Hz applies');
    assertEq(ov120.logicalConfigs[0].monitors[0].modeId, '2880x1800@120.000', 'manual 120Hz prefers fixed non-VRR mode');
    assertEq(ov120.logicalConfigs[1].monitors[0].modeId, '3840x2160@59.997', 'HDMI-1 preserved');
    assertEq(ov120.nextSaved['eDP-1'].prevModeId, '2880x1800@120.000+vrr', 'preserves original prevModeId');
    assertEq(ov120.nextSaved['eDP-1'].ecoModeId, '2880x1800@120.000', 'tracks manual 120Hz mode');
    assertEq(ov120.currentHz, 120, 'reports currentHz=120');

    // Manual 60Hz from 60Hz+vrr picks fixed 60.000
    const picked60 = pickManualDisplayMode(edpModes, '2880x1800@60.000+vrr', 60);
    assertEq(picked60.nextModeId, '2880x1800@60.000', 'manual 60Hz prefers fixed 60.000 over +vrr');

    // Simulate now at fixed 120Hz, then switch back to Auto in Eco -> returns to 60.000
    const stateAtFixed120 = JSON.parse(JSON.stringify(stateAt60));
    stateAtFixed120.monitors[0].modes[0].isCurrent = true;
    stateAtFixed120.monitors[0].modes[2].isCurrent = false;
    const backAutoEco = planDisplayRefreshTransition(stateAtFixed120, 60, null, ov120.nextSaved);
    assert(backAutoEco.apply, 'Auto in Eco drops 120Hz back down to 60Hz');
    assertEq(backAutoEco.logicalConfigs[0].monitors[0].modeId, '2880x1800@60.000', 'Auto in Eco picks 60.000');
    assertEq(backAutoEco.currentHz, 60, 'Auto in Eco reports currentHz=60');

    // Switch back to Auto in Balanced (autoTargetHz=0) -> restores pre-Eco 120+vrr
    const backAutoBal = planDisplayRefreshTransition(stateAtFixed120, 0, null, ov120.nextSaved);
    assert(backAutoBal.apply, 'Auto in Balanced restores original mode');
    assertEq(backAutoBal.logicalConfigs[0].monitors[0].modeId, '2880x1800@120.000+vrr', 'restores 120+vrr');
    assertEq(Object.keys(backAutoBal.nextSaved).length, 0, 'clears saved map in Balanced');
}

print('ALL GNOME FORMAT TESTS PASSED (9 suites, exhaustive status matrix OK)');

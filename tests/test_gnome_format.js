import {
    GRAPH_LEN,
    computePanelDisplay,
    formatDurationShort,
    makeCpuBar,
    makeSpark,
    resolveGraphSeries,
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
    });
    assertEq(d.barText, 'AC · 6.2W', 'AC hold must show live RAPL pkg watts, never empty');
    assertEq(d.graphLabel, 'CPU W ', 'AC hold switches graph label to CPU W');
    assert(Math.abs(d.graphW - 6.2) < 0.01, 'AC hold graphW uses live pkg_now_mw');
    assert(d.batLine.includes('CPU Pkg 6.2W'), 'AC hold batLine shows CPU Pkg');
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

print('ALL GNOME FORMAT TESTS PASSED (7 suites, exhaustive status matrix OK)');

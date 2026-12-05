import {
    computePanelDisplay,
    formatDurationShort,
    makeCpuBar,
    makeSpark,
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

print('ALL GNOME FORMAT TESTS PASSED (6 suites, exhaustive status matrix OK)');

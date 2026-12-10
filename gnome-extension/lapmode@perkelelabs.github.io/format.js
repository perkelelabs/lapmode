// Pure, GNOME-Shell-free formatting helpers for the lapmode panel indicator & popover.
// Unit-tested directly via `gjs -m tests/test_gnome_format.js`.

export const GRAPH_LEN = 36;
const SPARK_BARS = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

export function formatDurationShort(secs) {
    if (!secs || secs < 60)
        return null;
    const totalMins = Math.round(secs / 60);
    const h = Math.floor(totalMins / 60);
    const m = totalMins % 60;
    if (h > 0)
        return `${h}h ${m}m`;
    return `${m}m`;
}

export function makeSpark(arr, unit, len = GRAPH_LEN, live = null) {
    if (!arr.length)
        return {bars: '·'.padEnd(len, ' '), range: ''};
    const slice = arr.length > len ? arr.slice(arr.length - len) : arr;
    let min = Infinity;
    let max = -Infinity;
    for (const v of slice) {
        if (v < min) min = v;
        if (v > max) max = v;
    }
    const span = Math.max(max - min, 1.0);
    let bars = '';
    for (const v of slice) {
        const idx = Math.max(0, Math.min(7, Math.round(((v - min) / span) * 7)));
        bars += SPARK_BARS[idx];
    }
    bars = bars.padEnd(len, ' ');
    let rangeMin = min;
    let rangeMax = max;
    const liveThreshold = unit === 'W' ? 0.05 : 0;
    if (live !== null && Number.isFinite(live) && live > liveThreshold) {
        rangeMin = Math.min(rangeMin, live);
        rangeMax = Math.max(rangeMax, live);
    }
    const range = unit === 'W'
        ? `(${rangeMin.toFixed(1)}-${rangeMax.toFixed(1)}W)`
        : `(${Math.round(rangeMin)}-${Math.round(rangeMax)}°C)`;
    return {bars, range};
}

/**
 * Resolve sparkline series from daemon 10s-bucketed history when present,
 * falling back to local samples when talking to an older daemon.
 */
export function resolveGraphSeries(st, fallbackArr, kind, len = GRAPH_LEN) {
    let raw = null;
    if (st && kind === 'power') {
        const usePkg = Number(st.bat_now_mw || 0) <= 100 && Number(st.pkg_now_mw || st.pkg_mw || 0) > 50;
        const primaryKey = usePkg ? 'hist_pkg_dw' : 'hist_bat_dw';
        if (Array.isArray(st[primaryKey]) && st[primaryKey].length > 0)
            raw = st[primaryKey];
        else if (Array.isArray(st.hist_power_dw) && st.hist_power_dw.length > 0)
            raw = st.hist_power_dw;
    } else if (st) {
        const key = kind === 'pkg' ? 'hist_pkg_c' : 'hist_skin_c';
        if (Array.isArray(st[key]) && st[key].length > 0)
            raw = st[key];
    }
    if (raw && raw.length > 0) {
        const scaled = kind === 'power'
            ? raw.map(dw => Number(dw) / 10.0)
            : raw.map(v => Number(v));
        return scaled.length > len ? scaled.slice(scaled.length - len) : scaled;
    }
    return fallbackArr.length > len ? fallbackArr.slice(fallbackArr.length - len) : fallbackArr;
}

export function makeCpuBar(pct, width = 6) {
    const filled = Math.max(0, Math.min(width, Math.round((pct / 100) * width)));
    return '█'.repeat(filled) + '░'.repeat(width - filled);
}

/**
 * Compute top-bar icon name, always-non-empty label text, CSS tint, live graph wattage,
 * and popover battery summary from a daemon `STATUS` JSON object.
 */
export function computePanelDisplay(st) {
    const prof = st.effective_profile || 'balanced';
    const batPresent = Boolean(st.bat_present);
    const batStatus = String(st.bat_status || 'Unknown');
    const batPct = Number(st.bat_pct || 0);
    const nowW = Number(st.bat_now_mw || 0) / 1000.0;
    const avg5W = Number(st.avg5_mw || 0) / 1000.0;
    const pkgW = Number(st.pkg_now_mw || st.pkg_mw || 0) / 1000.0;
    const etaSecs = Number(st.bat_eta_secs || 0);
    const etaStr = formatDurationShort(etaSecs);
    const turboSecs = Number(st.turbo_remaining_secs || 0);

    const iconName = prof === 'power-saver'
        ? 'power-profile-power-saver-symbolic'
        : (prof === 'performance'
            ? 'power-profile-performance-symbolic'
            : 'power-profile-balanced-symbolic');

    const isCharging = batStatus === 'Charging';
    const isDischarging = batStatus === 'Discharging';

    const graphW = nowW > 0.1 ? nowW : (pkgW > 0.05 ? pkgW : avg5W);
    const graphLabel = (nowW <= 0.1 && pkgW > 0.05) ? 'CPU W ' : 'Power ';

    let barText = '';
    let tint = '';

    if (batPresent && isCharging) {
        const wPart = nowW > 0.2 ? `+${nowW.toFixed(1)}W` : 'AC';
        barText = etaStr ? `${wPart} · ${etaStr}` : wPart;
        tint = 'lapmode-label-charging';
    } else if (batPresent && isDischarging) {
        const dispW = nowW > 0.2 ? nowW : avg5W;
        const wPart = dispW > 0.2 ? `${dispW.toFixed(1)}W` : '';
        barText = (etaStr && wPart) ? `${etaStr} · ${wPart}` : (etaStr || wPart || `${batPct}%`);
        if (prof === 'performance' || dispW >= 18.0)
            tint = 'lapmode-label-hot';
        else if (dispW >= 11.0)
            tint = 'lapmode-label-warm';
        else if (prof === 'power-saver')
            tint = 'lapmode-label-eco';
    } else {
        // AC (Not charging / ThinkPad 80% threshold / Full / Desktop)
        const wDisp = nowW > 0.3 ? nowW : pkgW;
        barText = wDisp > 0.1 ? `AC · ${wDisp.toFixed(1)}W` : 'AC';
        tint = prof === 'performance' ? 'lapmode-label-hot' : 'lapmode-label-charging';
    }

    if (turboSecs > 0)
        barText = `⚡ ${barText}`;

    let batLine = '';
    if (batPresent && isCharging) {
        const etaTxt = etaStr ? ` · ~${etaStr} to full` : '';
        batLine = `Charging ${batPct}% · +${nowW.toFixed(1)}W${etaTxt}`;
    } else if (batPresent && isDischarging) {
        const avgTxt = avg5W > 0.2 ? ` (${avg5W.toFixed(1)}W avg)` : '';
        const etaTxt = etaStr ? ` · ~${etaStr} left` : '';
        batLine = `Battery ${batPct}% · ${nowW.toFixed(1)}W${avgTxt}${etaTxt}`;
    } else if (batPresent) {
        const pkgTxt = pkgW > 0.1 ? ` · CPU Pkg ${pkgW.toFixed(1)}W` : '';
        batLine = `${batStatus} ${batPct}%${pkgTxt}`;
    } else {
        batLine = `AC Power · CPU Pkg ${pkgW.toFixed(1)}W`;
    }

    return {iconName, barText, tint, graphW, graphLabel, batLine};
}

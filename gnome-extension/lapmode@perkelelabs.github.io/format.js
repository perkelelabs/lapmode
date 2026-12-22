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

export function formatChargerWatts(chargerMw) {
    const w = Number(chargerMw || 0) / 1000.0;
    if (!(w >= 1.0))
        return '';
    if (w < 10.0 && Math.abs(w - Math.round(w)) >= 0.05)
        return `${w.toFixed(1)}W`;
    return `${Math.round(w)}W`;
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
    const chargerStr = formatChargerWatts(st.charger_max_mw);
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
        const wPart = nowW > 0.2
            ? (chargerStr ? `+${nowW.toFixed(1)}/${chargerStr}` : `+${nowW.toFixed(1)}W`)
            : (chargerStr ? `AC ${chargerStr}` : 'AC');
        barText = etaStr ? `${wPart} · ${etaStr}` : wPart;
        tint = 'lapmode-label-charging';
    } else if (batPresent && isDischarging) {
        const dispW = nowW > 0.2 ? nowW : avg5W;
        if (chargerStr) {
            const wPart = dispW > 0.2 ? `-${dispW.toFixed(1)}/${chargerStr}` : `AC ${chargerStr}`;
            barText = etaStr ? `${wPart} · ${etaStr}` : wPart;
        } else {
            const wPart = dispW > 0.2 ? `${dispW.toFixed(1)}W` : '';
            barText = (etaStr && wPart) ? `${etaStr} · ${wPart}` : (etaStr || wPart || `${batPct}%`);
        }
        if (prof === 'performance' || dispW >= 18.0)
            tint = 'lapmode-label-hot';
        else if (dispW >= 11.0)
            tint = 'lapmode-label-warm';
        else if (prof === 'power-saver')
            tint = 'lapmode-label-eco';
    } else {
        // AC (Not charging / ThinkPad 80% threshold / Full / Desktop)
        const wDisp = nowW > 0.3 ? nowW : pkgW;
        const acPart = chargerStr ? `AC ${chargerStr}` : 'AC';
        barText = wDisp > 0.1 ? `${acPart} · ${wDisp.toFixed(1)}W` : acPart;
        tint = prof === 'performance' ? 'lapmode-label-hot' : 'lapmode-label-charging';
    }

    if (turboSecs > 0)
        barText = `⚡ ${barText}`;

    let batLine = '';
    if (batPresent && isCharging) {
        const chgTxt = chargerStr ? `/${chargerStr}` : 'W';
        const etaTxt = etaStr ? ` · ~${etaStr} to full` : '';
        batLine = `Charging ${batPct}% · +${nowW.toFixed(1)}${chgTxt}${etaTxt}`;
    } else if (batPresent && isDischarging) {
        const avgTxt = avg5W > 0.2 ? ` (${avg5W.toFixed(1)}W avg)` : '';
        const chgTxt = chargerStr ? ` · ${chargerStr} charger` : '';
        const etaTxt = etaStr ? ` · ~${etaStr} left` : '';
        batLine = `Battery ${batPct}% · ${nowW.toFixed(1)}W${avgTxt}${chgTxt}${etaTxt}`;
    } else if (batPresent) {
        const chgTxt = chargerStr ? ` · ${chargerStr}` : '';
        const pkgTxt = pkgW > 0.1 ? ` · CPU Pkg ${pkgW.toFixed(1)}W` : '';
        batLine = `${batStatus} ${batPct}%${chgTxt}${pkgTxt}`;
    } else {
        const chgTxt = chargerStr ? ` ${chargerStr}` : '';
        batLine = `AC Power${chgTxt} · CPU Pkg ${pkgW.toFixed(1)}W`;
    }

    return {iconName, barText, tint, graphW, graphLabel, batLine};
}

/**
 * Resolve desired built-in display refresh rate cap (Hz) from daemon STATUS JSON.
 * Uses `target_refresh_hz` when present; falls back to 60 Hz for `power-saver`
 * so Eco display downclocking also works against an older daemon.
 */
export function resolveTargetRefreshHz(st) {
    if (!st)
        return 0;
    if (typeof st.target_refresh_hz === 'number' && Number.isFinite(st.target_refresh_hz)) {
        const hz = Math.round(st.target_refresh_hz);
        return hz > 0 ? hz : 0;
    }
    const prof = st.base_profile || st.effective_profile;
    return prof === 'power-saver' ? 60 : 0;
}

function isVrrMode(mode) {
    if (!mode)
        return false;
    if (mode.refreshRateMode === 'variable')
        return true;
    return typeof mode.id === 'string' && mode.id.endsWith('+vrr');
}

/**
 * Pick an Eco display mode for a single monitor without changing resolution.
 * Returns `{nextModeId, prevModeId}` or `null` when no change is needed/available.
 */
export function pickEcoDisplayMode(modes, currentModeId, targetHz) {
    if (!Array.isArray(modes) || !modes.length || !(targetHz > 0))
        return null;
    const current = modes.find(m => m.id === currentModeId) || modes.find(m => m.isCurrent);
    if (!current || !(current.refreshRate > targetHz + 1.0))
        return null;

    const candidates = modes.filter(m =>
        m.width === current.width &&
        m.height === current.height &&
        m.refreshRate > 0 &&
        m.refreshRate <= targetHz + 1.0
    );
    if (!candidates.length)
        return null;

    // Prefer highest refresh rate within targetHz, breaking <=0.5 Hz ties toward fixed (non-VRR)
    // so eDP PSR / Panel Replay can engage cleanly instead of staying in 120Hz+vrr desktop mode.
    candidates.sort((a, b) => {
        if (Math.abs(a.refreshRate - b.refreshRate) > 0.5)
            return b.refreshRate - a.refreshRate;
        const aVrr = isVrrMode(a) ? 1 : 0;
        const bVrr = isVrrMode(b) ? 1 : 0;
        if (aVrr !== bVrr)
            return aVrr - bVrr;
        return b.refreshRate - a.refreshRate;
    });

    const picked = candidates[0];
    if (!picked || picked.id === current.id)
        return null;
    return {nextModeId: picked.id, prevModeId: current.id};
}

/**
 * Pick a specific manual refresh rate (e.g. 60 or 120 Hz) for a monitor without changing resolution.
 * Breaks <=0.5 Hz ties toward fixed (non-VRR) modes so 120 Hz desktop scrolling stays smooth
 * and 60 Hz saves maximum panel power.
 */
export function pickManualDisplayMode(modes, currentModeId, targetHz) {
    if (!Array.isArray(modes) || !modes.length || !(targetHz > 0))
        return null;
    const current = modes.find(m => m.id === currentModeId) || modes.find(m => m.isCurrent);
    if (!current)
        return null;

    const candidates = modes.filter(m =>
        m.width === current.width &&
        m.height === current.height &&
        Math.abs(m.refreshRate - targetHz) <= 2.5
    );
    if (!candidates.length)
        return null;

    candidates.sort((a, b) => {
        const da = Math.abs(a.refreshRate - targetHz);
        const db = Math.abs(b.refreshRate - targetHz);
        if (Math.abs(da - db) > 0.5)
            return da - db;
        const aVrr = isVrrMode(a) ? 1 : 0;
        const bVrr = isVrrMode(b) ? 1 : 0;
        if (aVrr !== bVrr)
            return aVrr - bVrr;
        return da - db;
    });

    const picked = candidates[0];
    if (!picked || picked.id === current.id)
        return null;
    return {nextModeId: picked.id, prevModeId: current.id, nextHz: Math.round(picked.refreshRate)};
}

function findCurrentMode(monitor) {
    return monitor.modes.find(m => m.isCurrent) || null;
}

function isBuiltinMonitor(monitor) {
    return Boolean(monitor?.isBuiltin) || /^eDP-/i.test(String(monitor?.connector || ''));
}

function buildMonitorOptions(props) {
    const out = {};
    if (!props)
        return out;
    if (typeof props.colorMode === 'number' && Number.isInteger(props.colorMode))
        out.colorMode = props.colorMode;
    if (typeof props.rgbRange === 'number' && Number.isInteger(props.rgbRange))
        out.rgbRange = props.rgbRange;
    if (typeof props.underscanning === 'boolean')
        out.underscanning = props.underscanning;
    return out;
}

function cloneSavedModes(savedModes) {
    const out = {};
    for (const [k, v] of Object.entries(savedModes || {})) {
        if (v && typeof v.prevModeId === 'string' && typeof v.ecoModeId === 'string')
            out[k] = {prevModeId: v.prevModeId, ecoModeId: v.ecoModeId};
    }
    return out;
}

function buildLogicalConfigs(state, byConnector, replacements) {
    const logicalMonitors = Array.isArray(state?.logicalMonitors) ? state.logicalMonitors : [];
    const logicalConfigs = [];
    for (const lm of logicalMonitors) {
        const monConfigs = [];
        for (const assigned of (lm.monitors || [])) {
            const m = byConnector.get(assigned.connector);
            const cur = m ? findCurrentMode(m) : null;
            if (!m || !cur)
                return [];
            const modeId = replacements.get(m.connector) || cur.id;
            monConfigs.push({
                connector: m.connector,
                modeId,
                options: buildMonitorOptions(m.props),
            });
        }
        logicalConfigs.push({
            x: lm.x,
            y: lm.y,
            scale: lm.scale,
            transform: lm.transform,
            isPrimary: Boolean(lm.isPrimary),
            monitors: monConfigs,
        });
    }
    return logicalConfigs;
}

/**
 * Plan a temporary (`ApplyMonitorsConfig` method=1) display mode transition for built-in panels.
 * Preserves external monitors, logical geometry, scaling, primary monitor, and color options,
 * and skips restoring if the user manually changed the mode while in Eco.
 */
export function planEcoDisplayTransition(state, targetHz, savedModes = {}) {
    const monitors = Array.isArray(state?.monitors) ? state.monitors : [];
    const nextSaved = cloneSavedModes(savedModes);

    const byConnector = new Map();
    for (const m of monitors)
        byConnector.set(m.connector, m);

    const replacements = new Map();

    if (targetHz > 0) {
        for (const m of monitors) {
            if (!isBuiltinMonitor(m))
                continue;
            const cur = findCurrentMode(m);
            if (!cur)
                continue;
            if (nextSaved[m.connector]) {
                // Already downclocked at or below targetHz: no-op.
                if (cur.refreshRate <= targetHz + 1.0)
                    continue;
            }
            const picked = pickEcoDisplayMode(m.modes, cur.id, targetHz);
            if (picked) {
                const prevModeId = nextSaved[m.connector]?.prevModeId || picked.prevModeId;
                nextSaved[m.connector] = {prevModeId, ecoModeId: picked.nextModeId};
                replacements.set(m.connector, picked.nextModeId);
            }
        }
    } else {
        for (const [connector, entry] of Object.entries(nextSaved)) {
            const m = byConnector.get(connector);
            const cur = m ? findCurrentMode(m) : null;
            if (m && cur && cur.id === entry.ecoModeId && m.modes.some(mode => mode.id === entry.prevModeId))
                replacements.set(connector, entry.prevModeId);
            delete nextSaved[connector];
        }
    }

    let activeEcoHz = 0;
    for (const [connector, entry] of Object.entries(nextSaved)) {
        const m = byConnector.get(connector);
        const cur = m ? findCurrentMode(m) : null;
        if (cur && cur.id === entry.ecoModeId) {
            activeEcoHz = Math.round(cur.refreshRate);
            break;
        }
    }
    if (activeEcoHz === 0 && replacements.size > 0 && targetHz > 0)
        activeEcoHz = targetHz;

    const logicalConfigs = replacements.size > 0
        ? buildLogicalConfigs(state, byConnector, replacements)
        : [];

    return {
        apply: logicalConfigs.length > 0,
        logicalConfigs,
        layoutMode: state?.layoutMode ?? null,
        supportsChangingLayoutMode: Boolean(state?.supportsChangingLayoutMode),
        nextSaved,
        activeEcoHz,
    };
}

/**
 * Plan built-in panel refresh transitions combining automatic profile cap (`autoTargetHz`)
 * with an optional explicit manual override (`manualOverrideHz`, e.g. 60 or 120).
 */
export function planDisplayRefreshTransition(state, autoTargetHz, manualOverrideHz, savedModes = {}) {
    const monitors = Array.isArray(state?.monitors) ? state.monitors : [];
    const builtin = monitors.find(isBuiltinMonitor) || null;
    const builtinCur = builtin ? findCurrentMode(builtin) : null;
    let currentHz = builtinCur ? Math.round(builtinCur.refreshRate) : 0;

    if (!(manualOverrideHz > 0)) {
        const ecoPlan = planEcoDisplayTransition(state, autoTargetHz, savedModes);
        if (ecoPlan.apply && builtin) {
            const repId = ecoPlan.logicalConfigs
                .flatMap(lm => lm.monitors)
                .find(m => m.connector === builtin.connector)?.modeId;
            const repMode = repId ? builtin.modes.find(m => m.id === repId) : null;
            if (repMode)
                currentHz = Math.round(repMode.refreshRate);
        }
        return {...ecoPlan, currentHz};
    }

    const nextSaved = cloneSavedModes(savedModes);
    const byConnector = new Map();
    for (const m of monitors)
        byConnector.set(m.connector, m);

    const replacements = new Map();
    for (const m of monitors) {
        if (!isBuiltinMonitor(m))
            continue;
        const cur = findCurrentMode(m);
        if (!cur)
            continue;
        const picked = pickManualDisplayMode(m.modes, cur.id, manualOverrideHz);
        if (picked) {
            const prevModeId = nextSaved[m.connector]?.prevModeId || picked.prevModeId;
            nextSaved[m.connector] = {prevModeId, ecoModeId: picked.nextModeId};
            replacements.set(m.connector, picked.nextModeId);
            if (m === builtin)
                currentHz = picked.nextHz;
        } else {
            const prevModeId = nextSaved[m.connector]?.prevModeId || cur.id;
            nextSaved[m.connector] = {prevModeId, ecoModeId: cur.id};
        }
    }

    const logicalConfigs = replacements.size > 0
        ? buildLogicalConfigs(state, byConnector, replacements)
        : [];

    return {
        apply: logicalConfigs.length > 0,
        logicalConfigs,
        layoutMode: state?.layoutMode ?? null,
        supportsChangingLayoutMode: Boolean(state?.supportsChangingLayoutMode),
        nextSaved,
        activeEcoHz: Math.round(manualOverrideHz),
        currentHz,
    };
}

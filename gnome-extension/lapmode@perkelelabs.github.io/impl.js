import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const _formatQuery = import.meta.url.includes('?')
    ? import.meta.url.slice(import.meta.url.indexOf('?'))
    : `?v=${Date.now()}`;
const {
    GRAPH_LEN,
    computePanelDisplay,
    makeCpuBar,
    makeSpark,
    planDisplayRefreshTransition,
    resolveGraphSeries,
    resolveTargetRefreshHz,
} = await import(`./format.js${_formatQuery}`);

const SOCKET_PATH = '/run/lapmode/control.sock';
const ECO_DISPLAY_STATE_FILE = 'lapmode-eco-display.json';
const DISPLAY_DBUS_NAME = 'org.gnome.Mutter.DisplayConfig';
const DISPLAY_DBUS_PATH = '/org/gnome/Mutter/DisplayConfig';
const INPUT_IDLE_MS = 10000;
const CLOSED_POLL_SEC = 3;
const OPEN_POLL_SEC = 1;

function sanitizeToken(raw) {
    if (!raw)
        return null;
    const norm = raw.trim().toLowerCase();
    if (!norm || norm.length > 64)
        return null;
    if (!/^[a-z0-9._@+-]+$/.test(norm))
        return null;
    return norm;
}

function collectFocusTokens(win) {
    const tokens = new Set();
    if (!win)
        return [];

    const sandboxId = sanitizeToken(win.get_sandboxed_app_id?.());
    if (sandboxId)
        tokens.add(sandboxId);

    const tracker = Shell.WindowTracker.get_default();
    const app = tracker.get_window_app(win);
    if (app) {
        const id = app.get_id();
        if (id) {
            const stripped = id.replace(/\.desktop$/i, '');
            const cleanId = sanitizeToken(stripped);
            if (cleanId)
                tokens.add(cleanId);
            const parts = stripped.split('.');
            const last = sanitizeToken(parts[parts.length - 1]);
            if (last && last.length >= 3 && last !== 'desktop' && last !== 'app')
                tokens.add(last);
        }
    }

    const wmInst = sanitizeToken(win.get_wm_class_instance?.());
    if (wmInst)
        tokens.add(wmInst);

    return Array.from(tokens);
}

function addIdTokens(tokens, rawId) {
    if (!rawId || typeof rawId !== 'string')
        return;
    const stripped = rawId.replace(/\.desktop$/i, '');
    const cleanId = sanitizeToken(stripped);
    if (cleanId)
        tokens.add(cleanId);
    const parts = stripped.split('.');
    const last = sanitizeToken(parts[parts.length - 1]);
    if (last && last.length >= 3 && last !== 'desktop' && last !== 'app')
        tokens.add(last);
}

function collectAppTokens(app, extraIds = []) {
    const tokens = new Set();
    let pid = 0;

    if (app) {
        try {
            addIdTokens(tokens, app.get_id?.());
            const wins = app.get_windows?.();
            if (Array.isArray(wins) && wins.length > 0) {
                const win = wins[0];
                const rawPid = typeof win?.get_pid === 'function' ? win.get_pid() : 0;
                if (Number.isInteger(rawPid) && rawPid > 2)
                    pid = rawPid;
                for (const tok of collectFocusTokens(win))
                    tokens.add(tok);
            }
        } catch (_err) {
            // Best-effort token extraction from Shell.App
        }
    }

    for (const id of extraIds)
        addIdTokens(tokens, id);

    return {pid, tokens: Array.from(tokens)};
}

function sendCommandAsync(payload, cancellable, callback = null) {
    const address = Gio.UnixSocketAddress.new(SOCKET_PATH);
    const client = new Gio.SocketClient();
    client.set_timeout(2);

    client.connect_async(address, cancellable, (src, res) => {
        let conn;
        try {
            conn = src.connect_finish(res);
        } catch (err) {
            if (callback)
                callback(err, null);
            return;
        }

        const outStream = conn.get_output_stream();
        const bytes = new GLib.Bytes(new TextEncoder().encode(`${payload}\n`));
        outStream.write_bytes_async(bytes, GLib.PRIORITY_DEFAULT, cancellable, (osrc, ores) => {
            try {
                osrc.write_bytes_finish(ores);
            } catch (err) {
                conn.close_async(GLib.PRIORITY_DEFAULT, null, null);
                if (callback)
                    callback(err, null);
                return;
            }

            if (!callback) {
                conn.close_async(GLib.PRIORITY_DEFAULT, null, null);
                return;
            }

            const dataIn = new Gio.DataInputStream({
                base_stream: conn.get_input_stream(),
            });
            dataIn.read_line_async(GLib.PRIORITY_DEFAULT, cancellable, (isrc, ires) => {
                let line = null;
                let readErr = null;
                try {
                    const [raw] = isrc.read_line_finish_utf8(ires);
                    line = raw;
                } catch (err) {
                    readErr = err;
                }
                conn.close_async(GLib.PRIORITY_DEFAULT, null, null);
                callback(readErr, line);
            });
        });
    });
}

class EcoDisplayController {
    constructor(cancellable, onStateChange = null) {
        this._cancellable = cancellable;
        this._onStateChange = onStateChange;
        this._statePath = `${GLib.get_user_runtime_dir()}/${ECO_DISPLAY_STATE_FILE}`;
        const loaded = this._loadState();
        this._savedModes = loaded.savedModes;
        this._manualOverrideHz = loaded.manualOverrideHz;
        this._lastBaseProfile = null;
        this._lastAutoTargetHz = 0;
        this._busy = false;
        this._pendingSync = false;
        this._activeEcoHz = 0;
        this._currentHz = 0;
    }

    get activeEcoHz() {
        return this._activeEcoHz;
    }

    get manualOverrideHz() {
        return this._manualOverrideHz;
    }

    get currentHz() {
        return this._currentHz;
    }

    syncProfile(baseProfile, autoTargetHz) {
        const norm = autoTargetHz > 0 ? Math.round(autoTargetHz) : 0;
        if (this._lastBaseProfile !== null && baseProfile && baseProfile !== this._lastBaseProfile) {
            if (this._manualOverrideHz !== null) {
                this._manualOverrideHz = null;
                this._saveState(this._savedModes, null);
            }
        }
        if (baseProfile)
            this._lastBaseProfile = baseProfile;
        this._lastAutoTargetHz = norm;

        if (norm === 0 && !this._manualOverrideHz && Object.keys(this._savedModes).length === 0) {
            this._activeEcoHz = 0;
            return;
        }
        this._pendingSync = true;
        if (!this._busy)
            this._drainNext();
    }

    setManualOverride(hz) {
        const norm = hz && hz > 0 ? Math.round(hz) : null;
        this._manualOverrideHz = norm;
        this._saveState(this._savedModes, norm);
        this._pendingSync = true;
        if (!this._busy)
            this._drainNext();
    }

    _loadState() {
        try {
            const [ok, bytes] = GLib.file_get_contents(this._statePath);
            if (!ok || !bytes)
                return {savedModes: {}, manualOverrideHz: null};
            const parsed = JSON.parse(new TextDecoder().decode(bytes));
            if (!parsed || typeof parsed !== 'object')
                return {savedModes: {}, manualOverrideHz: null};
            if ('savedModes' in parsed || 'manualOverrideHz' in parsed) {
                const savedModes = parsed.savedModes && typeof parsed.savedModes === 'object'
                    ? parsed.savedModes
                    : {};
                const manualOverrideHz = typeof parsed.manualOverrideHz === 'number' && parsed.manualOverrideHz > 0
                    ? Math.round(parsed.manualOverrideHz)
                    : null;
                return {savedModes, manualOverrideHz};
            }
            return {savedModes: parsed, manualOverrideHz: null};
        } catch (_err) {
            return {savedModes: {}, manualOverrideHz: null};
        }
    }

    _saveState(nextSaved, manualOverrideHz) {
        this._savedModes = nextSaved || {};
        this._manualOverrideHz = manualOverrideHz && manualOverrideHz > 0
            ? Math.round(manualOverrideHz)
            : null;
        try {
            if (Object.keys(this._savedModes).length === 0 && this._manualOverrideHz === null) {
                const f = Gio.File.new_for_path(this._statePath);
                if (f.query_exists(null))
                    f.delete(null);
            } else {
                GLib.file_set_contents(this._statePath, JSON.stringify({
                    savedModes: this._savedModes,
                    manualOverrideHz: this._manualOverrideHz,
                }));
            }
        } catch (_err) {
            // Runtime state persistence is best-effort
        }
    }

    _drainNext() {
        if (this._busy || !this._pendingSync)
            return;
        if (this._cancellable?.is_cancelled())
            return;

        this._pendingSync = false;
        const autoTargetHz = this._lastAutoTargetHz;
        const manualOverrideHz = this._manualOverrideHz;
        this._busy = true;

        Gio.DBus.session.call(
            DISPLAY_DBUS_NAME,
            DISPLAY_DBUS_PATH,
            DISPLAY_DBUS_NAME,
            'GetCurrentState',
            null,
            GLib.VariantType.new('(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})'),
            Gio.DBusCallFlags.NO_AUTO_START,
            2000,
            this._cancellable,
            (conn, res) => {
                let result;
                try {
                    result = conn.call_finish(res);
                } catch (err) {
                    if (!err.matches?.(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED))
                        console.warn('lapmode: DisplayConfig.GetCurrentState failed', err);
                    this._finishStep();
                    return;
                }

                try {
                    const state = this._unpackCurrentState(result);
                    const plan = planDisplayRefreshTransition(
                        state,
                        autoTargetHz,
                        manualOverrideHz,
                        this._savedModes
                    );
                    this._activeEcoHz = plan.activeEcoHz;
                    this._currentHz = plan.currentHz;
                    this._saveState(plan.nextSaved, this._manualOverrideHz);
                    if (!plan.apply) {
                        this._onStateChange?.();
                        this._finishStep();
                        return;
                    }
                    this._applyMonitorsConfig(state.serial, plan);
                } catch (err) {
                    console.warn('lapmode: DisplayConfig planning failed', err);
                    this._finishStep();
                }
            }
        );
    }

    _unpackCurrentState(variant) {
        const [serial, rawMonitors, rawLogical, rawProps] = variant.deepUnpack();
        const monitors = rawMonitors.map(([spec, rawModes, props]) => ({
            connector: spec[0],
            vendor: spec[1],
            product: spec[2],
            serial: spec[3],
            isBuiltin: Boolean(props?.['is-builtin']),
            props: {
                colorMode: typeof props?.['color-mode'] === 'number' ? props['color-mode'] : undefined,
                rgbRange: typeof props?.['rgb-range'] === 'number' ? props['rgb-range'] : undefined,
                underscanning: typeof props?.['is-underscanning'] === 'boolean'
                    ? props['is-underscanning']
                    : (typeof props?.underscanning === 'boolean' ? props.underscanning : undefined),
            },
            modes: rawModes.map(([id, width, height, refreshRate, _prefScale, _scales, modeProps]) => ({
                id,
                width,
                height,
                refreshRate,
                isCurrent: Boolean(modeProps?.['is-current']),
                refreshRateMode: typeof modeProps?.['refresh-rate-mode'] === 'string'
                    ? modeProps['refresh-rate-mode']
                    : null,
            })),
        }));

        const logicalMonitors = rawLogical.map(([x, y, scale, transform, isPrimary, assigned]) => ({
            x,
            y,
            scale,
            transform,
            isPrimary: Boolean(isPrimary),
            monitors: assigned.map(([connector]) => ({connector})),
        }));

        return {
            serial,
            monitors,
            logicalMonitors,
            layoutMode: typeof rawProps?.['layout-mode'] === 'number' ? rawProps['layout-mode'] : null,
            supportsChangingLayoutMode: Boolean(rawProps?.['supports-changing-layout-mode']),
        };
    }

    _applyMonitorsConfig(serial, plan) {
        const logicalTuples = plan.logicalConfigs.map(lm => [
            lm.x,
            lm.y,
            lm.scale,
            lm.transform,
            lm.isPrimary,
            lm.monitors.map(m => {
                const opts = {};
                if (typeof m.options?.colorMode === 'number')
                    opts['color-mode'] = GLib.Variant.new_uint32(m.options.colorMode);
                if (typeof m.options?.rgbRange === 'number')
                    opts['rgb-range'] = GLib.Variant.new_uint32(m.options.rgbRange);
                if (typeof m.options?.underscanning === 'boolean')
                    opts.underscanning = GLib.Variant.new_boolean(m.options.underscanning);
                return [m.connector, m.modeId, opts];
            }),
        ]);

        const properties = {};
        if (plan.supportsChangingLayoutMode && typeof plan.layoutMode === 'number')
            properties['layout-mode'] = GLib.Variant.new_uint32(plan.layoutMode);

        // method = 1 (temporary): never writes or overwrites ~/.config/monitors.xml
        const params = new GLib.Variant('(uua(iiduba(ssa{sv}))a{sv})', [
            serial,
            1,
            logicalTuples,
            properties,
        ]);

        Gio.DBus.session.call(
            DISPLAY_DBUS_NAME,
            DISPLAY_DBUS_PATH,
            DISPLAY_DBUS_NAME,
            'ApplyMonitorsConfig',
            params,
            null,
            Gio.DBusCallFlags.NO_AUTO_START,
            3000,
            this._cancellable,
            (conn, res) => {
                try {
                    conn.call_finish(res);
                    this._onStateChange?.();
                } catch (err) {
                    if (!err.matches?.(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED))
                        console.warn('lapmode: DisplayConfig.ApplyMonitorsConfig failed', err);
                } finally {
                    this._finishStep();
                }
            }
        );
    }

    _finishStep() {
        this._busy = false;
        if (this._pendingSync && !this._cancellable?.is_cancelled())
            this._drainNext();
    }
}

class LapmodePanelIndicator {
    constructor(cancellable) {
        this._cancellable = cancellable;
        this._destroyed = false;
        this._timerId = 0;
        this._actionTimers = new Set();
        this._ppdSignalId = 0;
        this._ppdRefreshId = 0;
        this._lastDbusProfile = null;
        this._isOpen = false;
        this._lastStatus = null;
        this._powerHist = [];
        this._pkgHist = [];
        this._skinHist = [];
        this._buttons = {};
        this._displayCtrl = new EcoDisplayController(cancellable, () => {
            if (this._lastStatus)
                this._updateModeBadge(this._lastStatus);
        });

        this.button = new PanelMenu.Button(0.5, 'lapmode', false);
        this.menu = this.button.menu;

        const panelBox = new St.BoxLayout({
            style_class: 'panel-status-menu-box lapmode-box',
        });

        this._icon = new St.Icon({
            icon_name: 'power-profile-balanced-symbolic',
            style_class: 'system-status-icon lapmode-icon',
        });

        this._label = new St.Label({
            text: 'lapmode',
            y_align: Clutter.ActorAlign.CENTER,
            style_class: 'lapmode-label',
        });

        panelBox.add_child(this._icon);
        panelBox.add_child(this._label);
        this.button.add_child(panelBox);

        this._buildMenu();

        this._menuOpenId = this.menu.connect('open-state-changed', (_menu, isOpen) => {
            this._isOpen = isOpen;
            this._rescheduleTimer();
            if (isOpen)
                this.refresh();
        });

        try {
            this._ppdSignalId = Gio.DBus.system.signal_subscribe(
                'org.freedesktop.UPower.PowerProfiles',
                'org.freedesktop.DBus.Properties',
                'PropertiesChanged',
                '/org/freedesktop/UPower/PowerProfiles',
                'org.freedesktop.UPower.PowerProfiles',
                Gio.DBusSignalFlags.NONE,
                (_conn, _sender, _path, _iface, _signal, params) => {
                    this._onPpdPropertiesChanged(params);
                }
            );
        } catch (_err) {
            this._ppdSignalId = 0;
        }

        this.refresh();
        this._rescheduleTimer();
    }

    _onPpdPropertiesChanged(params) {
        try {
            const [_iface, changedProps] = params.deepUnpack();
            const rawProp = changedProps?.ActiveProfile;
            const rawStr = rawProp && typeof rawProp.deepUnpack === 'function'
                ? rawProp.deepUnpack()
                : rawProp;
            const nextProf = typeof rawStr === 'string' ? rawStr.trim() : '';
            if (!nextProf)
                return;
            const prevProf = this._lastDbusProfile ?? this._lastStatus?.base_profile ?? null;
            this._lastDbusProfile = nextProf;
            if (prevProf !== null && nextProf !== prevProf)
                this._showProfileOsd(nextProf);
            if (this._ppdRefreshId) {
                GLib.source_remove(this._ppdRefreshId);
                this._ppdRefreshId = 0;
            }
            this._ppdRefreshId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 150, () => {
                this._ppdRefreshId = 0;
                this.refresh();
                return GLib.SOURCE_REMOVE;
            });
        } catch (_err) {
            // Ignore malformed D-Bus signals
        }
    }

    _showProfileOsd(profile) {
        try {
            const iconName = profile === 'power-saver'
                ? 'power-profile-power-saver-symbolic'
                : (profile === 'performance'
                    ? 'power-profile-performance-symbolic'
                    : 'power-profile-balanced-symbolic');
            const label = profile === 'power-saver'
                ? 'Power Saver'
                : (profile === 'performance' ? 'Performance' : 'Balanced');
            const gicon = Gio.ThemedIcon.new(iconName);
            if (typeof Main.osdWindowManager?.showAll === 'function')
                Main.osdWindowManager.showAll(gicon, label);
            else if (typeof Main.osdWindowManager?.show === 'function')
                Main.osdWindowManager.show(-1, gicon, label);
        } catch (_err) {
            // OSD is purely visual; ignore if shell OSD manager changes
        }
    }

    _addContainerRow(child) {
        const item = new PopupMenu.PopupBaseMenuItem({
            reactive: false,
            can_focus: false,
            style_class: 'lapmode-popover-item',
        });
        item.add_child(child);
        this.menu.addMenuItem(item);
        return item;
    }

    _makePill(label, onClick) {
        const btn = new St.Button({
            label,
            style_class: 'lapmode-pill',
            reactive: true,
            can_focus: true,
        });
        btn.connect('clicked', onClick);
        return btn;
    }

    _buildMenu() {
        // Header row: title + mode badge + turbo
        const hdrBox = new St.BoxLayout({style_class: 'lapmode-header-row', x_expand: true});
        this._headerTitle = new St.Label({
            text: 'lapmode',
            y_align: Clutter.ActorAlign.CENTER,
            style_class: 'lapmode-header',
        });
        this._modeBadge = new St.Label({
            text: 'BALANCED',
            y_align: Clutter.ActorAlign.CENTER,
            style_class: 'lapmode-badge',
        });
        this._turboBadge = new St.Label({
            text: 'turbo:ON',
            y_align: Clutter.ActorAlign.CENTER,
            x_expand: true,
            x_align: Clutter.ActorAlign.END,
            style_class: 'lapmode-mono-dim',
        });
        hdrBox.add_child(this._headerTitle);
        hdrBox.add_child(this._modeBadge);
        hdrBox.add_child(this._turboBadge);
        this._addContainerRow(hdrBox);

        // Telemetry lines
        this._batLine = new St.Label({text: 'Connecting...', style_class: 'lapmode-detail'});
        this._addContainerRow(this._batLine);

        this._thermLine = new St.Label({text: '', style_class: 'lapmode-detail'});
        this._addContainerRow(this._thermLine);

        this._laneLine = new St.Label({text: '', style_class: 'lapmode-mono-dim'});
        this._addContainerRow(this._laneLine);

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        // Live rolling graphs
        this._powerGraphLbl = new St.Label({text: 'Power  ·', style_class: 'lapmode-graph-power'});
        this._addContainerRow(this._powerGraphLbl);

        this._cpuGraphLbl = new St.Label({text: 'CPU °C ·', style_class: 'lapmode-graph-cpu'});
        this._addContainerRow(this._cpuGraphLbl);

        this._skinGraphLbl = new St.Label({text: 'Skin°C ·', style_class: 'lapmode-graph-skin'});
        this._addContainerRow(this._skinGraphLbl);

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        // Live per-CPU bars (2 columns: P-cores left, LP-E right)
        this._cpuHeaderLbl = new St.Label({
            text: 'P-CORES [0-3]              LP-E [4-7]',
            style_class: 'lapmode-mono-dim',
        });
        this._addContainerRow(this._cpuHeaderLbl);

        this._cpuRowLabels = [];
        for (let i = 0; i < 4; i++) {
            const lbl = new St.Label({text: '', style_class: 'lapmode-mono'});
            this._addContainerRow(lbl);
            this._cpuRowLabels.push(lbl);
        }

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        // Active apps
        this._pAppsLbl = new St.Label({text: '▲ P-CORE: -', style_class: 'lapmode-pcore-txt'});
        this._addContainerRow(this._pAppsLbl);
        this._eAppsLbl = new St.Label({text: '▼ LP-E  : -', style_class: 'lapmode-ecore-txt'});
        this._addContainerRow(this._eAppsLbl);

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        // Controls row 1: Modes
        const modeRow = new St.BoxLayout({style_class: 'lapmode-ctrl-row'});
        modeRow.add_child(new St.Label({text: 'Mode', y_align: Clutter.ActorAlign.CENTER, style_class: 'lapmode-ctrl-label'}));
        this._buttons.eco = this._makePill('Eco', () => this._runAction('PROFILE power-saver', 'Mode -> Power Saver'));
        this._buttons.bal = this._makePill('Balanced', () => this._runAction('PROFILE balanced', 'Mode -> Balanced'));
        this._buttons.perf = this._makePill('Perf', () => this._runAction('PROFILE performance', 'Mode -> Performance'));
        modeRow.add_child(this._buttons.eco);
        modeRow.add_child(this._buttons.bal);
        modeRow.add_child(this._buttons.perf);
        this._addContainerRow(modeRow);

        // Controls row 1b: Built-in display refresh rate override
        const dispRow = new St.BoxLayout({style_class: 'lapmode-ctrl-row'});
        dispRow.add_child(new St.Label({text: 'Display', y_align: Clutter.ActorAlign.CENTER, style_class: 'lapmode-ctrl-label'}));
        this._buttons.dispAuto = this._makePill('Auto', () => this._setDisplayHz(null, 'Display -> Auto'));
        this._buttons.disp60 = this._makePill('60Hz', () => this._setDisplayHz(60, 'Display -> 60Hz'));
        this._buttons.disp120 = this._makePill('120Hz', () => this._setDisplayHz(120, 'Display -> 120Hz'));
        dispRow.add_child(this._buttons.dispAuto);
        dispRow.add_child(this._buttons.disp60);
        dispRow.add_child(this._buttons.disp120);
        this._addContainerRow(dispRow);

        // Controls row 2: CPU Turbo & 5m Full Send
        const boostRow = new St.BoxLayout({style_class: 'lapmode-ctrl-row'});
        boostRow.add_child(new St.Label({text: 'Boost', y_align: Clutter.ActorAlign.CENTER, style_class: 'lapmode-ctrl-label'}));
        this._buttons.turboOn = this._makePill('Turbo ON', () => this._runAction('TURBO_BOOST on', 'CPU Turbo -> ON'));
        this._buttons.turboOff = this._makePill('Turbo OFF', () => this._runAction('TURBO_BOOST off', 'CPU Turbo -> OFF'));
        this._buttons.full5m = this._makePill('5m Send', () => {
            const active = (this._lastStatus?.turbo_remaining_secs || 0) > 0;
            this._runAction(active ? 'TURBO 0' : 'TURBO 300', active ? '5m Full Send OFF' : '5m Full Send ON');
        });
        boostRow.add_child(this._buttons.turboOn);
        boostRow.add_child(this._buttons.turboOff);
        boostRow.add_child(this._buttons.full5m);
        this._addContainerRow(boostRow);

        // Controls row 3: BG LP-E Cores
        const bgRow = new St.BoxLayout({style_class: 'lapmode-ctrl-row'});
        bgRow.add_child(new St.Label({text: 'BG LP-E', y_align: Clutter.ActorAlign.CENTER, style_class: 'lapmode-ctrl-label'}));
        this._buttons.bg1 = this._makePill('1 Core', () => this._runAction('BG_POOL e-1', 'BG -> 1 LP-E core'));
        this._buttons.bgHalf = this._makePill('Half', () => this._runAction('BG_POOL e-half', 'BG -> half LP-E cores'));
        this._buttons.bgAll = this._makePill('All E', () => this._runAction('BG_POOL e', 'BG -> all LP-E cores'));
        bgRow.add_child(this._buttons.bg1);
        bgRow.add_child(this._buttons.bgHalf);
        bgRow.add_child(this._buttons.bgAll);
        this._addContainerRow(bgRow);

        // Controls row 4: LP-E Max MHz
        const freqRow = new St.BoxLayout({style_class: 'lapmode-ctrl-row'});
        freqRow.add_child(new St.Label({text: 'LP-E MHz', y_align: Clutter.ActorAlign.CENTER, style_class: 'lapmode-ctrl-label'}));
        this._buttons.f1000 = this._makePill('1000', () => this._runAction('LPE_MAX 1000', 'LP-E cap -> 1000 MHz'));
        this._buttons.f1300 = this._makePill('1300', () => this._runAction('LPE_MAX 1300', 'LP-E cap -> 1300 MHz'));
        this._buttons.f1600 = this._makePill('1600', () => this._runAction('LPE_MAX 1600', 'LP-E cap -> 1600 MHz'));
        this._buttons.f2400 = this._makePill('2400', () => this._runAction('LPE_MAX 2400', 'LP-E cap -> 2400 MHz'));
        this._buttons.fMax = this._makePill('Max', () => this._runAction('LPE_MAX 0', 'LP-E cap -> max'));
        freqRow.add_child(this._buttons.f1000);
        freqRow.add_child(this._buttons.f1300);
        freqRow.add_child(this._buttons.f1600);
        freqRow.add_child(this._buttons.f2400);
        freqRow.add_child(this._buttons.fMax);
        this._addContainerRow(freqRow);

        // Controls row 5: Dual-Fan Presets
        const fanRow = new St.BoxLayout({style_class: 'lapmode-ctrl-row'});
        fanRow.add_child(new St.Label({text: 'Fans', y_align: Clutter.ActorAlign.CENTER, style_class: 'lapmode-ctrl-label'}));
        this._buttons.fanAuto = this._makePill('Auto', () => this._runFan('auto auto', 'Fans -> Auto'));
        this._buttons.fanF2 = this._makePill('F2:1', () => this._runFan('0 1', 'Fan2 only (0/1)'));
        this._buttons.fanF1 = this._makePill('F1:1', () => this._runFan('1 0', 'Fan1 only (1/0)'));
        this._buttons.fanBoth1 = this._makePill('1/1', () => this._runFan('1 1', 'Both fans lvl 1'));
        this._buttons.fanOff = this._makePill('Off', () => this._runFan('0 0', 'Fans Off (auto >=75°C)'));
        fanRow.add_child(this._buttons.fanAuto);
        fanRow.add_child(this._buttons.fanF2);
        fanRow.add_child(this._buttons.fanF1);
        fanRow.add_child(this._buttons.fanBoth1);
        fanRow.add_child(this._buttons.fanOff);
        this._addContainerRow(fanRow);

        // Controls row 6: Fan 1 independent
        const f1Row = new St.BoxLayout({style_class: 'lapmode-ctrl-row'});
        f1Row.add_child(new St.Label({text: 'Fan 1', y_align: Clutter.ActorAlign.CENTER, style_class: 'lapmode-ctrl-label'}));
        this._buttons.f1A = this._makePill('A', () => this._runFan('f1 auto', 'Fan1 -> Auto'));
        this._buttons.f1_0 = this._makePill('0', () => this._runFan('f1 0', 'Fan1 -> 0'));
        this._buttons.f1_1 = this._makePill('1', () => this._runFan('f1 1', 'Fan1 -> 1'));
        this._buttons.f1_2 = this._makePill('2', () => this._runFan('f1 2', 'Fan1 -> 2'));
        this._buttons.f1_3 = this._makePill('3', () => this._runFan('f1 3', 'Fan1 -> 3'));
        this._buttons.f1_5 = this._makePill('5', () => this._runFan('f1 5', 'Fan1 -> 5'));
        f1Row.add_child(this._buttons.f1A);
        f1Row.add_child(this._buttons.f1_0);
        f1Row.add_child(this._buttons.f1_1);
        f1Row.add_child(this._buttons.f1_2);
        f1Row.add_child(this._buttons.f1_3);
        f1Row.add_child(this._buttons.f1_5);
        this._addContainerRow(f1Row);

        // Controls row 7: Fan 2 independent
        const f2Row = new St.BoxLayout({style_class: 'lapmode-ctrl-row'});
        f2Row.add_child(new St.Label({text: 'Fan 2', y_align: Clutter.ActorAlign.CENTER, style_class: 'lapmode-ctrl-label'}));
        this._buttons.f2A = this._makePill('A', () => this._runFan('f2 auto', 'Fan2 -> Auto'));
        this._buttons.f2_0 = this._makePill('0', () => this._runFan('f2 0', 'Fan2 -> 0'));
        this._buttons.f2_1 = this._makePill('1', () => this._runFan('f2 1', 'Fan2 -> 1'));
        this._buttons.f2_2 = this._makePill('2', () => this._runFan('f2 2', 'Fan2 -> 2'));
        this._buttons.f2_3 = this._makePill('3', () => this._runFan('f2 3', 'Fan2 -> 3'));
        this._buttons.f2_5 = this._makePill('5', () => this._runFan('f2 5', 'Fan2 -> 5'));
        f2Row.add_child(this._buttons.f2A);
        f2Row.add_child(this._buttons.f2_0);
        f2Row.add_child(this._buttons.f2_1);
        f2Row.add_child(this._buttons.f2_2);
        f2Row.add_child(this._buttons.f2_3);
        f2Row.add_child(this._buttons.f2_5);
        this._addContainerRow(f2Row);

        // Footer: Reset + toast
        const footRow = new St.BoxLayout({style_class: 'lapmode-ctrl-row', x_expand: true});
        this._buttons.reset = this._makePill('Reset Defaults', () => {
            this._displayCtrl?.setManualOverride(null);
            this._runAction('RESET_TUNING', 'Reset overrides & fan');
        });
        this._toastLbl = new St.Label({
            text: '',
            y_align: Clutter.ActorAlign.CENTER,
            x_expand: true,
            x_align: Clutter.ActorAlign.END,
            style_class: 'lapmode-toast',
        });
        footRow.add_child(this._buttons.reset);
        footRow.add_child(this._toastLbl);
        this._addContainerRow(footRow);
    }

    _rescheduleTimer() {
        if (this._timerId) {
            GLib.source_remove(this._timerId);
            this._timerId = 0;
        }
        const secs = this._isOpen ? OPEN_POLL_SEC : CLOSED_POLL_SEC;
        this._timerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, secs, () => {
            this.refresh();
            return GLib.SOURCE_CONTINUE;
        });
    }

    _isAlive() {
        return !this._destroyed && !!this.button && !!this._cancellable && !this._cancellable.is_cancelled();
    }

    _setDisplayHz(hz, toastText) {
        if (!this._isAlive())
            return;
        this._displayCtrl?.setManualOverride(hz);
        this._toastLbl.set_text(toastText);
        this._updateDisplayPills();
    }

    _updateDisplayPills() {
        if (!this._isAlive())
            return;
        const manualHz = this._displayCtrl?.manualOverrideHz ?? null;
        this._setPillActive(this._buttons.dispAuto, manualHz === null ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.disp60, manualHz === 60 ? 'lapmode-pill-active-eco' : '');
        this._setPillActive(this._buttons.disp120, manualHz === 120 ? 'lapmode-pill-active-warn' : '');
    }

    _runAction(cmd, toastText) {
        if (!this._isAlive())
            return;
        const cancellable = this._cancellable;
        sendCommandAsync(cmd, cancellable, (err, line) => {
            if (!this._isAlive() || this._cancellable !== cancellable)
                return;
            if (err || !line) {
                this._toastLbl.set_text('Daemon error');
                return;
            }
            if (line.startsWith('OK'))
                this._toastLbl.set_text(toastText);
            else
                this._toastLbl.set_text(line);
            const tid = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 120, () => {
                this._actionTimers.delete(tid);
                if (this._isAlive())
                    this.refresh();
                return GLib.SOURCE_REMOVE;
            });
            this._actionTimers.add(tid);
        });
    }

    _runFan(args, label) {
        if (!this._isAlive())
            return;
        const cancellable = this._cancellable;
        sendCommandAsync(`FAN ${args}`, cancellable, (err, line) => {
            if (!this._isAlive() || this._cancellable !== cancellable)
                return;
            if (err || !line) {
                this._toastLbl.set_text('Fan error');
                return;
            }
            if (line.startsWith('OK'))
                this._toastLbl.set_text(label);
            else if (line.includes('dual_fan_unavailable'))
                this._toastLbl.set_text('Load lapmode_fan.ko for dual-fan');
            else if (line.includes('fan_control_disabled'))
                this._toastLbl.set_text('Load lapmode_fan.ko or fan_control=1');
            else
                this._toastLbl.set_text(line);
            const tid = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 150, () => {
                this._actionTimers.delete(tid);
                if (this._isAlive())
                    this.refresh();
                return GLib.SOURCE_REMOVE;
            });
            this._actionTimers.add(tid);
        });
    }

    refresh() {
        if (!this._isAlive())
            return;
        const cancellable = this._cancellable;
        sendCommandAsync('STATUS', cancellable, (err, line) => {
            if (!this._isAlive() || this._cancellable !== cancellable)
                return;
            if (err || !line) {
                this._setOffline();
                return;
            }
            try {
                const st = JSON.parse(line);
                this._applyStatus(st);
            } catch (_e) {
                this._setOffline();
            }
        });
    }

    _setLabelStyle(extraClass) {
        this._label.style_class = extraClass
            ? `lapmode-label ${extraClass}`
            : 'lapmode-label';
    }

    _setPillActive(btn, activeClass) {
        btn.style_class = activeClass ? `lapmode-pill ${activeClass}` : 'lapmode-pill';
    }

    _setOffline() {
        if (!this._isAlive())
            return;
        this._lastStatus = null;
        this._icon.icon_name = 'power-profile-balanced-symbolic';
        this._label.set_text('off');
        this._setLabelStyle('lapmode-label-offline');
        this._modeBadge.set_text('OFFLINE');
        this._batLine.set_text('lapmode.service is not running');
    }

    _pushHist(arr, val) {
        if (val > 0) {
            arr.push(val);
            while (arr.length > GRAPH_LEN)
                arr.shift();
        }
    }

    _updateModeBadge(st) {
        if (!this._isAlive())
            return;
        const prof = st.effective_profile || 'balanced';
        const onAc = Boolean(st.on_ac);
        const turboSecs = Number(st.turbo_remaining_secs || 0);
        const idleQuiet = Boolean(st.idle_quiet);
        const manualHz = this._displayCtrl?.manualOverrideHz ?? null;
        const ecoHz = this._displayCtrl?.activeEcoHz || 0;
        const hzTag = manualHz
            ? ` · ${manualHz}Hz*`
            : (ecoHz > 0 ? ` · ${ecoHz}Hz` : '');

        if (prof === 'power-saver') {
            this._modeBadge.set_text(`${idleQuiet ? 'ECO IDLE' : 'ECO'}${hzTag}`);
            this._modeBadge.style_class = 'lapmode-badge lapmode-badge-eco';
        } else if (prof === 'performance') {
            this._modeBadge.set_text(`${turboSecs > 0 ? `FULL SEND ${turboSecs}s` : 'PERFORMANCE'}${manualHz ? hzTag : ''}`);
            this._modeBadge.style_class = 'lapmode-badge lapmode-badge-perf';
        } else if (idleQuiet) {
            this._modeBadge.set_text(`${onAc ? 'BALANCED AC IDLE' : 'BALANCED IDLE'}${manualHz ? hzTag : ''}`);
            this._modeBadge.style_class = onAc
                ? 'lapmode-badge'
                : 'lapmode-badge lapmode-badge-eco';
        } else {
            this._modeBadge.set_text(`${onAc ? 'BALANCED AC++' : 'BALANCED'}${manualHz ? hzTag : ''}`);
            this._modeBadge.style_class = 'lapmode-badge';
        }
        this._updateDisplayPills();
    }

    _applyStatus(st) {
        if (!this._isAlive())
            return;
        this._lastStatus = st;
        const prof = st.effective_profile || 'balanced';
        const baseProf = st.base_profile || prof;
        this._lastDbusProfile = baseProf;
        this._displayCtrl?.syncProfile(baseProf, resolveTargetRefreshHz(st));
        const onAc = Boolean(st.on_ac);
        const noTurbo = Boolean(st.no_turbo);
        const turboSecs = Number(st.turbo_remaining_secs || 0);
        const pkgC = Number(st.pkg_temp_c || 0);
        const skinC = Number(st.skin_temp_c || 0);
        const wifiC = Number(st.wifi_temp_c || 0);

        const disp = computePanelDisplay(st);
        const graphW = disp.graphW;
        this._pushHist(this._powerHist, graphW);
        this._pushHist(this._pkgHist, pkgC);
        this._pushHist(this._skinHist, skinC);

        this._icon.icon_name = disp.iconName;
        this._label.set_text(disp.barText);
        this._setLabelStyle(disp.tint);

        // Header badge & turbo
        const idleQuiet = Boolean(st.idle_quiet);
        this._updateModeBadge(st);
        this._turboBadge.set_text(noTurbo ? 'turbo:OFF' : 'turbo:ON');
        this._batLine.set_text(disp.batLine);

        // Thermal & Dual-Fan line
        const f1Lvl = st.fan1_level || st.fan_level || 'auto';
        const f2Lvl = st.fan2_level || st.fan_level || 'auto';
        const fanRpms = Array.isArray(st.fan_rpms) ? st.fan_rpms : [];
        const thermParts = [];
        if (pkgC > 0) thermParts.push(`CPU ${pkgC}°C`);
        if (skinC > 0) thermParts.push(`Skin ${skinC}°C`);
        if (wifiC > 0) thermParts.push(`WiFi ${wifiC}°C`);
        if (fanRpms.length >= 2)
            thermParts.push(`F1:${fanRpms[0]}[${f1Lvl === 'auto' ? 'A' : f1Lvl}] F2:${fanRpms[1]}[${f2Lvl === 'auto' ? 'A' : f2Lvl}]`);
        else
            thermParts.push(`Fan ${st.fan_rpm || 0} RPM [${f1Lvl}]`);
        this._thermLine.set_text(thermParts.join(' · '));

        // Focus & BG lane
        const focusLabel = st.focused || 'fallback';
        const idleTxt = st.input_idle ? (st.idle_media_keep ? ' [media]' : ' [idle]') : '';
        const bgCpus = st.bg_cpus || '4-5';
        const bgPool = st.bg_pool || 'e-half';
        const lpeMhz = Number(st.lpe_max_mhz || 0);
        const lpeTxt = lpeMhz > 0 ? `${lpeMhz}MHz` : 'max';
        const ovTxt = st.has_override ? ' *' : '';
        this._laneLine.set_text(`Focus: ${focusLabel}${idleTxt}  |  BG: ${bgCpus} (${lpeTxt})${ovTxt}`);

        // Live graphs (daemon 10s-bucketed history; 36 bars = 6m)
        const pSeries = resolveGraphSeries(st, this._powerHist, 'power', GRAPH_LEN);
        const pg = makeSpark(pSeries, 'W', GRAPH_LEN, graphW);
        this._powerGraphLbl.set_text(`${disp.graphLabel} ${pg.bars} ${graphW.toFixed(1).padStart(4)}W ${pg.range}`);
        this._powerGraphLbl.style_class = graphW >= 18.0
            ? 'lapmode-graph-power lapmode-graph-hot'
            : (graphW >= 11.0 ? 'lapmode-graph-power lapmode-graph-warm' : 'lapmode-graph-power');

        const cSeries = resolveGraphSeries(st, this._pkgHist, 'pkg', GRAPH_LEN);
        const cg = makeSpark(cSeries, 'C', GRAPH_LEN, pkgC);
        this._cpuGraphLbl.set_text(`CPU °C ${cg.bars} ${String(pkgC).padStart(4)}°C ${cg.range}`);
        this._cpuGraphLbl.style_class = pkgC >= 70
            ? 'lapmode-graph-cpu lapmode-graph-hot'
            : (pkgC >= 55 ? 'lapmode-graph-cpu lapmode-graph-warm' : 'lapmode-graph-cpu');

        const sSeries = resolveGraphSeries(st, this._skinHist, 'skin', GRAPH_LEN);
        const sg = makeSpark(sSeries, 'C', GRAPH_LEN, skinC);
        this._skinGraphLbl.set_text(`Skin°C ${sg.bars} ${String(skinC).padStart(4)}°C ${sg.range}`);
        this._skinGraphLbl.style_class = skinC >= 47
            ? 'lapmode-graph-skin lapmode-graph-hot'
            : (skinC >= 41 ? 'lapmode-graph-skin lapmode-graph-warm' : 'lapmode-graph-skin');

        // Per-CPU 2-column bars
        const cpus = Array.isArray(st.cpus) ? st.cpus : [];
        const pCpus = cpus.filter(c => c.kind === 'P');
        const eCpus = cpus.filter(c => c.kind === 'E');
        const rows = Math.max(pCpus.length, eCpus.length, 4);
        for (let i = 0; i < this._cpuRowLabels.length; i++) {
            const pc = pCpus[i];
            const ec = eCpus[i];
            const left = pc
                ? `P${pc.id} ${makeCpuBar(pc.busy)} ${String(pc.busy).padStart(3)}% ${String(pc.mhz).padStart(4)}MHz`
                : '';
            const right = ec
                ? `E${ec.id} ${makeCpuBar(ec.busy)} ${String(ec.busy).padStart(3)}% ${String(ec.mhz).padStart(4)}MHz`
                : '';
            this._cpuRowLabels[i].set_text(
                i < rows ? `${left.padEnd(26)}  ${right}` : ''
            );
        }

        // Apps summary
        const pApps = Array.isArray(st.p_apps) ? st.p_apps : [];
        const eApps = Array.isArray(st.e_apps) ? st.e_apps : [];
        this._pAppsLbl.set_text(
            prof === 'performance'
                ? `▲ P-CORE: ALL (${pApps.join(', ')})`
                : `▲ P-CORE: ${pApps.length ? pApps.join(', ') : (idleQuiet ? '(sleeping - LP-E only)' : '(compositor only)')}`
        );
        this._eAppsLbl.set_text(
            prof === 'performance'
                ? '▼ LP-E  : (none pinned - Full Send)'
                : `▼ LP-E  : ${eApps.length ? eApps.join(', ') : '(none)'}`
        );

        // Highlight active control pills
        this._setPillActive(this._buttons.eco, baseProf === 'power-saver' && turboSecs === 0 ? 'lapmode-pill-active-eco' : '');
        this._setPillActive(this._buttons.bal, baseProf === 'balanced' && turboSecs === 0 ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.perf, baseProf === 'performance' && turboSecs === 0 ? 'lapmode-pill-active-perf' : '');

        this._setPillActive(this._buttons.turboOn, !noTurbo ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.turboOff, noTurbo ? 'lapmode-pill-active-warn' : '');
        this._setPillActive(this._buttons.full5m, turboSecs > 0 ? 'lapmode-pill-active-perf' : '');
        this._buttons.full5m.label = turboSecs > 0 ? `Stop (${turboSecs}s)` : '5m Send';

        this._setPillActive(this._buttons.bg1, bgPool === 'e-1' ? 'lapmode-pill-active-eco' : '');
        this._setPillActive(this._buttons.bgHalf, bgPool === 'e-half' ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.bgAll, bgPool === 'e' ? 'lapmode-pill-active-warn' : '');

        this._setPillActive(this._buttons.f1000, lpeMhz === 1000 ? 'lapmode-pill-active-eco' : '');
        this._setPillActive(this._buttons.f1300, lpeMhz === 1300 ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.f1600, lpeMhz === 1600 ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.f2400, lpeMhz === 2400 ? 'lapmode-pill-active-warn' : '');
        this._setPillActive(this._buttons.fMax, lpeMhz === 0 ? 'lapmode-pill-active-perf' : '');

        this._setPillActive(this._buttons.fanAuto, f1Lvl === 'auto' && f2Lvl === 'auto' ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.fanF2, f1Lvl === '0' && f2Lvl === '1' ? 'lapmode-pill-active-eco' : '');
        this._setPillActive(this._buttons.fanF1, f1Lvl === '1' && f2Lvl === '0' ? 'lapmode-pill-active-warn' : '');
        this._setPillActive(this._buttons.fanBoth1, f1Lvl === '1' && f2Lvl === '1' ? 'lapmode-pill-active-warn' : '');
        this._setPillActive(this._buttons.fanOff, f1Lvl === '0' && f2Lvl === '0' ? 'lapmode-pill-active-perf' : '');

        this._setPillActive(this._buttons.f1A, f1Lvl === 'auto' ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.f1_0, f1Lvl === '0' ? 'lapmode-pill-active-eco' : '');
        this._setPillActive(this._buttons.f1_1, f1Lvl === '1' ? 'lapmode-pill-active-warn' : '');
        this._setPillActive(this._buttons.f1_2, f1Lvl === '2' ? 'lapmode-pill-active-warn' : '');
        this._setPillActive(this._buttons.f1_3, f1Lvl === '3' ? 'lapmode-pill-active-perf' : '');
        this._setPillActive(this._buttons.f1_5, f1Lvl === '5' ? 'lapmode-pill-active-perf' : '');

        this._setPillActive(this._buttons.f2A, f2Lvl === 'auto' ? 'lapmode-pill-active' : '');
        this._setPillActive(this._buttons.f2_0, f2Lvl === '0' ? 'lapmode-pill-active-eco' : '');
        this._setPillActive(this._buttons.f2_1, f2Lvl === '1' ? 'lapmode-pill-active-eco' : '');
        this._setPillActive(this._buttons.f2_2, f2Lvl === '2' ? 'lapmode-pill-active-warn' : '');
        this._setPillActive(this._buttons.f2_3, f2Lvl === '3' ? 'lapmode-pill-active-perf' : '');
        this._setPillActive(this._buttons.f2_5, f2Lvl === '5' ? 'lapmode-pill-active-perf' : '');
    }

    destroy() {
        this._destroyed = true;
        for (const tid of this._actionTimers)
            GLib.source_remove(tid);
        this._actionTimers.clear();
        if (this._ppdSignalId) {
            try {
                Gio.DBus.system.signal_unsubscribe(this._ppdSignalId);
            } catch (_err) {
                // Ignore unsubscribe error on teardown
            }
            this._ppdSignalId = 0;
        }
        if (this._ppdRefreshId) {
            GLib.source_remove(this._ppdRefreshId);
            this._ppdRefreshId = 0;
        }
        if (this._timerId) {
            GLib.source_remove(this._timerId);
            this._timerId = 0;
        }
        if (this._menuOpenId && this.menu) {
            this.menu.disconnect(this._menuOpenId);
            this._menuOpenId = 0;
        }
        if (this.button) {
            this.button.destroy();
            this.button = null;
        }
    }
}

export class LapmodeRuntime {
    constructor(ext) {
        this._uuid = ext.uuid;
    }

    enable() {
        this._cancellable = new Gio.Cancellable();
        this._lastPayload = null;
        this._isIdle = false;
        this._idleMonitor = null;
        this._idleWatchId = 0;
        this._activeWatchId = 0;
        this._runRetryTimerId = 0;
        this._messageTraySignals = [];
        this._notifSources = new Map();
        this._notifs = new Map();
        this._appSystem = null;
        this._appStateSignalId = 0;

        this._indicator = new LapmodePanelIndicator(this._cancellable);
        Main.panel.addToStatusArea(this._uuid, this._indicator.button, 1, 'right');

        this._focusSignalId = global.display.connect('notify::focus-window', () => {
            this._isIdle = false;
            this._reportFocus(false);
        });

        this._hookNotifications();
        this._hookAppLaunch();

        try {
            this._idleMonitor = global.backend.get_core_idle_monitor();
            if (this._idleMonitor) {
                this._idleWatchId = this._idleMonitor.add_idle_watch(INPUT_IDLE_MS, () => {
                    this._isIdle = true;
                    sendCommandAsync('INPUT IDLE', this._cancellable);
                    this._armActiveWatch();
                });
            }
        } catch (_err) {
            this._idleMonitor = null;
        }

        try {
            const sockFile = Gio.File.new_for_path(SOCKET_PATH);
            this._sockMonitor = sockFile.monitor_file(Gio.FileMonitorFlags.NONE, this._cancellable);
            this._sockMonitorId = this._sockMonitor.connect('changed', (_mon, _file, _other, eventType) => {
                if (eventType === Gio.FileMonitorEvent.CREATED ||
                    eventType === Gio.FileMonitorEvent.CHANGES_DONE_HINT ||
                    eventType === Gio.FileMonitorEvent.ATTRIBUTE_CHANGED) {
                    this._reportFocus(true);
                    this._indicator?.refresh();
                }
            });
        } catch (_err) {
            this._sockMonitor = null;
        }

        try {
            const runDir = Gio.File.new_for_path('/run');
            this._runMonitor = runDir.monitor_directory(Gio.FileMonitorFlags.NONE, this._cancellable);
            this._runMonitorId = this._runMonitor.connect('changed', (_mon, file, _other, eventType) => {
                if (file?.get_basename() === 'lapmode' &&
                    eventType === Gio.FileMonitorEvent.CREATED) {
                    if (this._runRetryTimerId) {
                        GLib.source_remove(this._runRetryTimerId);
                        this._runRetryTimerId = 0;
                    }
                    const cancellable = this._cancellable;
                    this._runRetryTimerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 200, () => {
                        this._runRetryTimerId = 0;
                        if (!this._cancellable || this._cancellable !== cancellable || cancellable.is_cancelled())
                            return GLib.SOURCE_REMOVE;
                        this._reportFocus(true);
                        this._indicator?.refresh();
                        return GLib.SOURCE_REMOVE;
                    });
                }
            });
        } catch (_err) {
            this._runMonitor = null;
        }

        this._reportFocus(true);
    }

    _armActiveWatch() {
        if (!this._idleMonitor || this._activeWatchId)
            return;
        try {
            this._activeWatchId = this._idleMonitor.add_user_active_watch(() => {
                this._activeWatchId = 0;
                if (this._isIdle) {
                    this._isIdle = false;
                    sendCommandAsync('INPUT ACTIVE', this._cancellable);
                }
            });
        } catch (_err) {
            this._activeWatchId = 0;
        }
    }

    disable() {
        if (this._cancellable) {
            this._cancellable.cancel();
            this._cancellable = null;
        }
        if (this._runRetryTimerId) {
            GLib.source_remove(this._runRetryTimerId);
            this._runRetryTimerId = 0;
        }
        if (this._indicator) {
            this._indicator.destroy();
            this._indicator = null;
        }
        if (this._idleMonitor) {
            if (this._idleWatchId) {
                this._idleMonitor.remove_watch(this._idleWatchId);
                this._idleWatchId = 0;
            }
            if (this._activeWatchId) {
                this._idleMonitor.remove_watch(this._activeWatchId);
                this._activeWatchId = 0;
            }
            this._idleMonitor = null;
        }
        if (this._runMonitor && this._runMonitorId) {
            this._runMonitor.disconnect(this._runMonitorId);
            this._runMonitorId = null;
        }
        if (this._runMonitor) {
            this._runMonitor.cancel();
            this._runMonitor = null;
        }
        if (this._sockMonitor && this._sockMonitorId) {
            this._sockMonitor.disconnect(this._sockMonitorId);
            this._sockMonitorId = null;
        }
        if (this._sockMonitor) {
            this._sockMonitor.cancel();
            this._sockMonitor = null;
        }
        if (this._focusSignalId) {
            global.display.disconnect(this._focusSignalId);
            this._focusSignalId = null;
        }
        this._unhookNotifications();
        this._unhookAppLaunch();
        this._lastPayload = null;
    }

    _hookNotifications() {
        try {
            if (!Main.messageTray)
                return;
            this._messageTraySignals.push(
                Main.messageTray.connect('source-added', (_tray, source) => {
                    this._trackNotificationSource(source);
                }),
                Main.messageTray.connect('source-removed', (_tray, source) => {
                    this._untrackNotificationSource(source);
                })
            );
            for (const source of Main.messageTray.getSources?.() || [])
                this._trackNotificationSource(source);
        } catch (_err) {
            // Defensive: GNOME Shell messageTray internals may vary
        }
    }

    _unhookNotifications() {
        for (const id of this._messageTraySignals || []) {
            try {
                Main.messageTray?.disconnect(id);
            } catch (_err) {
                // Ignore disconnect errors on teardown
            }
        }
        this._messageTraySignals = [];

        if (this._notifs) {
            for (const [notif, ids] of this._notifs.entries()) {
                for (const id of ids) {
                    try {
                        notif.disconnect(id);
                    } catch (_err) {
                        // Ignore already-disposed notifications
                    }
                }
            }
            this._notifs.clear();
        }

        if (this._notifSources) {
            for (const [source, ids] of this._notifSources.entries()) {
                for (const id of ids) {
                    try {
                        source.disconnect(id);
                    } catch (_err) {
                        // Ignore already-destroyed sources
                    }
                }
            }
            this._notifSources.clear();
        }
    }

    _trackNotificationSource(source) {
        if (!source || this._notifSources.has(source))
            return;
        try {
            const ids = [
                source.connect('notification-added', (_src, notif) => {
                    this._trackNotification(source, notif);
                }),
                source.connect('destroy', () => {
                    this._untrackNotificationSource(source);
                }),
            ];
            this._notifSources.set(source, ids);
            for (const notif of source.notifications || [])
                this._trackNotification(source, notif);
        } catch (_err) {
            // Ignore transient source errors
        }
    }

    _untrackNotificationSource(source) {
        const ids = this._notifSources?.get(source);
        if (!ids)
            return;
        this._notifSources.delete(source);
        for (const id of ids) {
            try {
                source.disconnect(id);
            } catch (_err) {
                // Ignore disconnect errors on teardown
            }
        }
    }

    _trackNotification(source, notif) {
        if (!notif || this._notifs.has(notif))
            return;
        try {
            const ids = [
                notif.connect('activated', () => {
                    this._isIdle = false;
                    this._reportActivationForSource(source);
                }),
                notif.connect('destroy', () => {
                    this._untrackNotification(notif);
                }),
            ];
            this._notifs.set(notif, ids);
        } catch (_err) {
            // Ignore notification hook errors
        }
    }

    _untrackNotification(notif) {
        const ids = this._notifs?.get(notif);
        if (!ids)
            return;
        this._notifs.delete(notif);
        for (const id of ids) {
            try {
                notif.disconnect(id);
            } catch (_err) {
                // Ignore disconnect errors on teardown
            }
        }
    }

    _hookAppLaunch() {
        try {
            this._appSystem = Shell.AppSystem.get_default();
            if (!this._appSystem)
                return;
            this._appStateSignalId = this._appSystem.connect('app-state-changed', (_sys, app) => {
                try {
                    if (app?.get_state?.() === Shell.AppState.STARTING) {
                        this._isIdle = false;
                        this._reportActivationForApp(app);
                    }
                } catch (_err) {
                    // Ignore transient app-state query errors
                }
            });
        } catch (_err) {
            this._appSystem = null;
            this._appStateSignalId = 0;
        }
    }

    _unhookAppLaunch() {
        if (this._appSystem && this._appStateSignalId) {
            try {
                this._appSystem.disconnect(this._appStateSignalId);
            } catch (_err) {
                // Ignore disconnect errors on teardown
            }
        }
        this._appStateSignalId = 0;
        this._appSystem = null;
    }

    _reportActivationForSource(source) {
        if (!this._cancellable || this._cancellable.is_cancelled() || !source)
            return;
        try {
            const appSys = Shell.AppSystem.get_default();
            const rawAppId = source._appId || source.policy?.id || null;
            const app = source.app ||
                source._app ||
                (rawAppId ? appSys?.lookup_app(`${rawAppId.replace(/\.desktop$/i, '')}.desktop`) : null);
            const {pid, tokens} = collectAppTokens(app, [
                source._appId,
                source.policy?.id,
                source._appName,
            ]);
            if (pid === 0 && tokens.length === 0)
                return;
            const payload = `ACTIVATE ${pid}${tokens.length ? ' ' + tokens.join(' ') : ''}`;
            sendCommandAsync(payload, this._cancellable);
        } catch (_err) {
            // Best-effort notification pre-boost
        }
    }

    _reportActivationForApp(app) {
        if (!this._cancellable || this._cancellable.is_cancelled() || !app)
            return;
        try {
            const {pid, tokens} = collectAppTokens(app);
            if (pid === 0 && tokens.length === 0)
                return;
            const payload = `ACTIVATE ${pid}${tokens.length ? ' ' + tokens.join(' ') : ''}`;
            sendCommandAsync(payload, this._cancellable);
        } catch (_err) {
            // Best-effort app launch pre-boost
        }
    }

    _reportFocus(force) {
        if (!this._cancellable || this._cancellable.is_cancelled())
            return;
        const win = global.display.get_focus_window();
        if (!win)
            return;

        const rawPid = typeof win.get_pid === 'function' ? win.get_pid() : 0;
        const pid = Number.isInteger(rawPid) && rawPid > 2 ? rawPid : 0;
        const tokens = collectFocusTokens(win);
        if (pid === 0 && tokens.length === 0)
            return;

        const payload = `FOCUS ${pid}${tokens.length ? ' ' + tokens.join(' ') : ''}`;
        if (!force && payload === this._lastPayload)
            return;
        this._lastPayload = payload;
        sendCommandAsync(payload, this._cancellable);
    }
}

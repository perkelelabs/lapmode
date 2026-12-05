import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import St from 'gi://St';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const SOCKET_PATH = '/run/lapmode/control.sock';
const INPUT_IDLE_MS = 10000;
const STATUS_POLL_SEC = 3;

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

function formatDurationShort(secs) {
    if (!secs || secs < 60)
        return null;
    const totalMins = Math.round(secs / 60);
    const h = Math.floor(totalMins / 60);
    const m = totalMins % 60;
    if (h > 0)
        return `${h}h ${m}m`;
    return `${m}m`;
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

class LapmodePanelIndicator {
    constructor(cancellable) {
        this._cancellable = cancellable;
        this._timerId = 0;
        this._lastStatus = null;

        this.button = new PanelMenu.Button(0.0, 'lapmode', false);
        this.menu = this.button.menu;

        const box = new St.BoxLayout({
            style_class: 'panel-status-menu-box lapmode-box',
        });

        this._label = new St.Label({
            text: '',
            y_align: Clutter.ActorAlign.CENTER,
            style_class: 'lapmode-label',
        });

        box.add_child(this._label);
        this.button.add_child(box);

        this._headerItem = new PopupMenu.PopupMenuItem('lapmode: connecting...', {
            reactive: false,
            can_focus: false,
        });
        this._headerItem.label.add_style_class_name('lapmode-header');
        this.menu.addMenuItem(this._headerItem);

        this._batteryItem = new PopupMenu.PopupMenuItem('', {
            reactive: false,
            can_focus: false,
        });
        this._batteryItem.label.add_style_class_name('lapmode-detail');
        this.menu.addMenuItem(this._batteryItem);

        this._thermalItem = new PopupMenu.PopupMenuItem('', {
            reactive: false,
            can_focus: false,
        });
        this._thermalItem.label.add_style_class_name('lapmode-detail');
        this.menu.addMenuItem(this._thermalItem);

        this._laneItem = new PopupMenu.PopupMenuItem('', {
            reactive: false,
            can_focus: false,
        });
        this._laneItem.label.add_style_class_name('lapmode-detail');
        this.menu.addMenuItem(this._laneItem);

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        this._ecoItem = new PopupMenu.PopupMenuItem('Power Saver (Eco)');
        this._ecoItem.connect('activate', () => this._runAction('PROFILE power-saver'));
        this.menu.addMenuItem(this._ecoItem);

        this._balItem = new PopupMenu.PopupMenuItem('Balanced');
        this._balItem.connect('activate', () => this._runAction('PROFILE balanced'));
        this.menu.addMenuItem(this._balItem);

        this._perfItem = new PopupMenu.PopupMenuItem('Performance (Full Send)');
        this._perfItem.connect('activate', () => this._runAction('PROFILE performance'));
        this.menu.addMenuItem(this._perfItem);

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        this._turboItem = new PopupMenu.PopupMenuItem('5m Full Send Turbo');
        this._turboItem.connect('activate', () => {
            const active = (this._lastStatus?.turbo_remaining_secs || 0) > 0;
            this._runAction(active ? 'TURBO 0' : 'TURBO 300');
        });
        this.menu.addMenuItem(this._turboItem);

        this._menuOpenId = this.menu.connect('open-state-changed', (_menu, isOpen) => {
            if (isOpen)
                this.refresh();
        });

        this.refresh();
        this._timerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, STATUS_POLL_SEC, () => {
            this.refresh();
            return GLib.SOURCE_CONTINUE;
        });
    }

    _runAction(cmd) {
        sendCommandAsync(cmd, this._cancellable, () => {
            GLib.timeout_add(GLib.PRIORITY_DEFAULT, 120, () => {
                this.refresh();
                return GLib.SOURCE_REMOVE;
            });
        });
    }

    refresh() {
        sendCommandAsync('STATUS', this._cancellable, (err, line) => {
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

    _setOffline() {
        this._lastStatus = null;
        this._label.set_text('');
        this._setLabelStyle('lapmode-label-offline');
        this._headerItem.label.set_text('lapmode: daemon offline');
        this._batteryItem.label.set_text('');
        this._thermalItem.label.set_text('');
        this._laneItem.label.set_text('');
    }

    _applyStatus(st) {
        this._lastStatus = st;
        const prof = st.effective_profile || 'balanced';
        const onAc = Boolean(st.on_ac);
        const batPresent = Boolean(st.bat_present);
        const batStatus = st.bat_status || 'Unknown';
        const batPct = Number(st.bat_pct || 0);
        const nowW = Number(st.bat_now_mw || 0) / 1000.0;
        const avg5W = Number(st.avg5_mw || 0) / 1000.0;
        const etaSecs = Number(st.bat_eta_secs || 0);
        const etaStr = formatDurationShort(etaSecs);
        const turboSecs = Number(st.turbo_remaining_secs || 0);

        // Top-bar label: concise battery ETA + watts on battery, or +watts + time-to-full on AC
        let barText = '';
        let tint = '';

        if (batPresent) {
            if (batStatus === 'Charging') {
                const wPart = nowW > 0.2 ? `+${nowW.toFixed(1)}W` : 'AC';
                barText = etaStr ? `${wPart} · ${etaStr}` : wPart;
                tint = 'lapmode-label-charging';
            } else if (batStatus === 'Discharging') {
                const dispW = nowW > 0.2 ? nowW : avg5W;
                const wPart = dispW > 0.2 ? `${dispW.toFixed(1)}W` : '';
                if (etaStr && wPart)
                    barText = `${etaStr} · ${wPart}`;
                else
                    barText = etaStr || wPart;

                if (prof === 'performance' || dispW >= 18.0)
                    tint = 'lapmode-label-hot';
                else if (dispW >= 11.0)
                    tint = 'lapmode-label-warm';
                else if (prof === 'power-saver')
                    tint = 'lapmode-label-eco';
            } else if (batStatus === 'Full' || batStatus === 'Not charging') {
                barText = nowW > 0.3 ? `AC · ${nowW.toFixed(1)}W` : 'AC';
                tint = 'lapmode-label-charging';
            }
        } else {
            barText = prof === 'performance' ? 'Perf' : '';
        }

        if (turboSecs > 0 && barText)
            barText = `⚡ ${barText}`;

        this._label.set_text(barText);
        this._setLabelStyle(tint);

        // Popup menu details
        let profLabel = 'Balanced';
        if (prof === 'power-saver')
            profLabel = 'Power Saver (Eco)';
        else if (prof === 'performance')
            profLabel = turboSecs > 0 ? `Full Send (${turboSecs}s)` : 'Performance';
        else if (onAc)
            profLabel = 'Balanced (AC++)';

        this._headerItem.label.set_text(`lapmode · ${profLabel}`);

        if (batPresent) {
            if (batStatus === 'Charging') {
                const etaTxt = etaStr ? ` · ~${etaStr} to full` : '';
                this._batteryItem.label.set_text(
                    `Charging ${batPct}% · +${nowW.toFixed(1)} W${etaTxt}`
                );
            } else if (batStatus === 'Discharging') {
                const avgTxt = avg5W > 0.2 ? ` (${avg5W.toFixed(1)} W avg)` : '';
                const etaTxt = etaStr ? ` · ~${etaStr} left` : '';
                this._batteryItem.label.set_text(
                    `Battery ${batPct}% · ${nowW.toFixed(1)} W${avgTxt}${etaTxt}`
                );
            } else {
                this._batteryItem.label.set_text(
                    `Battery ${batPct}% (${batStatus})`
                );
            }
        } else {
            this._batteryItem.label.set_text('AC Power');
        }

        const pkgC = Number(st.pkg_temp_c || 0);
        const skinC = Number(st.skin_temp_c || 0);
        const fanRpm = Number(st.fan_rpm || 0);
        const thermParts = [];
        if (pkgC > 0)
            thermParts.push(`CPU ${pkgC}°C`);
        if (skinC > 0)
            thermParts.push(`Skin ${skinC}°C`);
        thermParts.push(`Fan ${fanRpm} RPM`);
        this._thermalItem.label.set_text(thermParts.join(' · '));

        const focusLabel = st.focused || 'fallback';
        const idleTxt = st.input_idle
            ? (st.idle_media_keep ? ' [media]' : ' [idle]')
            : '';
        const bgCpus = st.bg_cpus || '4-5';
        const lpeMhz = Number(st.lpe_max_mhz || 0);
        const lpeTxt = lpeMhz > 0 ? `${lpeMhz} MHz` : 'max';
        this._laneItem.label.set_text(
            `Focus: ${focusLabel}${idleTxt} · BG: ${bgCpus} (${lpeTxt})`
        );

        const baseProf = st.base_profile || prof;
        this._ecoItem.setOrnament(
            baseProf === 'power-saver' && turboSecs === 0
                ? PopupMenu.Ornament.DOT
                : PopupMenu.Ornament.NONE
        );
        this._balItem.setOrnament(
            baseProf === 'balanced' && turboSecs === 0
                ? PopupMenu.Ornament.DOT
                : PopupMenu.Ornament.NONE
        );
        this._perfItem.setOrnament(
            baseProf === 'performance' && turboSecs === 0
                ? PopupMenu.Ornament.DOT
                : PopupMenu.Ornament.NONE
        );
        this._turboItem.label.set_text(
            turboSecs > 0
                ? `Cancel Full Send (${turboSecs}s left)`
                : '5m Full Send Turbo'
        );
    }

    destroy() {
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

export default class LapmodeFocusBridge extends Extension {
    enable() {
        this._cancellable = new Gio.Cancellable();
        this._lastPayload = null;
        this._isIdle = false;
        this._idleMonitor = null;
        this._idleWatchId = 0;
        this._activeWatchId = 0;

        this._indicator = new LapmodePanelIndicator(this._cancellable);
        Main.panel.addToStatusArea(this.uuid, this._indicator.button, 1, 'right');

        this._focusSignalId = global.display.connect('notify::focus-window', () => {
            this._isIdle = false;
            this._reportFocus(false);
        });

        // Event-driven keyboard/mouse idle detection (zero polling)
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

        // Re-sync current focused window automatically whenever lapmode.service restarts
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

        // Also watch /run in case /run/lapmode directory itself is recreated
        try {
            const runDir = Gio.File.new_for_path('/run');
            this._runMonitor = runDir.monitor_directory(Gio.FileMonitorFlags.NONE, this._cancellable);
            this._runMonitorId = this._runMonitor.connect('changed', (_mon, file, _other, eventType) => {
                if (file?.get_basename() === 'lapmode' &&
                    eventType === Gio.FileMonitorEvent.CREATED) {
                    GLib.timeout_add(GLib.PRIORITY_DEFAULT, 200, () => {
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
        if (this._cancellable) {
            this._cancellable.cancel();
            this._cancellable = null;
        }
        this._lastPayload = null;
    }

    _reportFocus(force) {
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

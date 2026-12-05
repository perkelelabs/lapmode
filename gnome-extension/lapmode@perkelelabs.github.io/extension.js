import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const SOCKET_PATH = '/run/lapmode/control.sock';
const INPUT_IDLE_MS = 10000;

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

function sendFocusAsync(payload, cancellable) {
    const address = Gio.UnixSocketAddress.new(SOCKET_PATH);
    const client = new Gio.SocketClient();
    client.set_timeout(1);

    client.connect_async(address, cancellable, (src, res) => {
        let conn;
        try {
            conn = src.connect_finish(res);
        } catch (_err) {
            return;
        }

        const outStream = conn.get_output_stream();
        const bytes = new GLib.Bytes(new TextEncoder().encode(`${payload}\n`));
        outStream.write_bytes_async(bytes, GLib.PRIORITY_DEFAULT, cancellable, (osrc, ores) => {
            try {
                osrc.write_bytes_finish(ores);
            } catch (_err) {
                // ignore transient socket errors
            }
            conn.close_async(GLib.PRIORITY_DEFAULT, null, null);
        });
    });
}

export default class LapmodeFocusBridge extends Extension {
    enable() {
        this._cancellable = new Gio.Cancellable();
        this._lastPayload = null;
        this._isIdle = false;
        this._idleMonitor = null;
        this._idleWatchId = 0;
        this._activeWatchId = 0;

        this._focusSignalId = global.display.connect('notify::focus-window', () => {
            this._isIdle = false;
            this._reportFocus(false);
        });

        // Event-driven keyboard/mouse idle detection (zero polling):
        // After INPUT_IDLE_MS without input -> INPUT IDLE (daemon drops quiet focused apps to LP-E).
        // On the very first keystroke or mouse move -> INPUT ACTIVE (<1ms snap back to P-cores).
        try {
            this._idleMonitor = global.backend.get_core_idle_monitor();
            if (this._idleMonitor) {
                this._idleWatchId = this._idleMonitor.add_idle_watch(INPUT_IDLE_MS, () => {
                    this._isIdle = true;
                    sendFocusAsync('INPUT IDLE', this._cancellable);
                    this._armActiveWatch();
                });
            }
        } catch (_err) {
            this._idleMonitor = null;
        }

        // Re-sync current focused window automatically whenever lapmode.service restarts
        // and recreates /run/lapmode/control.sock (pure inotify via monitor_file).
        try {
            const sockFile = Gio.File.new_for_path(SOCKET_PATH);
            this._sockMonitor = sockFile.monitor_file(Gio.FileMonitorFlags.NONE, this._cancellable);
            this._sockMonitorId = this._sockMonitor.connect('changed', (_mon, _file, _other, eventType) => {
                if (eventType === Gio.FileMonitorEvent.CREATED ||
                    eventType === Gio.FileMonitorEvent.CHANGES_DONE_HINT ||
                    eventType === Gio.FileMonitorEvent.ATTRIBUTE_CHANGED) {
                    this._reportFocus(true);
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
                    sendFocusAsync('INPUT ACTIVE', this._cancellable);
                }
            });
        } catch (_err) {
            this._activeWatchId = 0;
        }
    }

    disable() {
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

        // Note: sandboxed Flatpaks may report pid 0 or a container-namespaced pid;
        // daemon validates peer ownership and falls back cleanly to app/cgroup tokens.
        const rawPid = typeof win.get_pid === 'function' ? win.get_pid() : 0;
        const pid = Number.isInteger(rawPid) && rawPid > 2 ? rawPid : 0;
        const tokens = collectFocusTokens(win);
        if (pid === 0 && tokens.length === 0)
            return;

        const payload = `FOCUS ${pid}${tokens.length ? ' ' + tokens.join(' ') : ''}`;
        if (!force && payload === this._lastPayload)
            return;
        this._lastPayload = payload;
        sendFocusAsync(payload, this._cancellable);
    }
}

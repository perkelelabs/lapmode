import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

// Thin hot-reloadable loader shim: GNOME Shell caches `extension.js` by URL for the
// session, so dynamically importing `./impl.js?v=<timestamp>` lets `gnome-extensions
// disable && gnome-extensions enable` hot-reload every edit live without logging out.
export default class LapmodeExtension extends Extension {
    enable() {
        this._epoch = (this._epoch || 0) + 1;
        const myEpoch = this._epoch;
        this._runtime = null;

        import(`./impl.js?v=${Date.now()}_${myEpoch}`)
            .then(mod => {
                if (this._epoch !== myEpoch)
                    return;
                this._runtime = new mod.LapmodeRuntime(this);
                this._runtime.enable();
            })
            .catch(err => console.error('lapmode: failed to load impl.js', err));
    }

    disable() {
        this._epoch = (this._epoch || 0) + 1;
        if (this._runtime) {
            this._runtime.disable();
            this._runtime = null;
        }
    }
}

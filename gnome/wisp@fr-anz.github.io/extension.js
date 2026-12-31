// Window list, focus, placement and workspaces for Wisp on GNOME, plus pinning of the Wisp HUD.
// It never captures the screen or injects input: those go through the portal, with the user's consent.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const IFACE = `<node>
  <interface name="dev.wisp.Shell">
    <method name="Snapshot"><arg type="s" name="json" direction="out"/></method>
    <method name="HudCapabilities"><arg type="s" name="json" direction="out"/></method>
    <method name="RegisterHud">
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="json" direction="out"/>
    </method>
    <method name="UnregisterHud"/>
    <method name="RegisterHudParent">
      <arg type="s" name="app_id" direction="in"/>
      <arg type="u" name="hud_pid" direction="in"/>
      <arg type="s" name="json" direction="out"/>
    </method>
    <method name="UnregisterHudParent"><arg type="u" name="hud_pid" direction="in"/></method>
    <method name="FocusWindow"><arg type="t" name="id" direction="in"/></method>
    <method name="PlaceWindow">
      <arg type="t" name="id" direction="in"/>
      <arg type="u" name="x" direction="in"/>
      <arg type="u" name="y" direction="in"/>
      <arg type="b" name="placed" direction="out"/>
    </method>
    <method name="FocusWorkspace"><arg type="u" name="index" direction="in"/></method>
  </interface>
</node>`;
const BUS = 'org.freedesktop.DBus';
const BUS_PATH = '/org/freedesktop/DBus';
const OVERLAY = 'wisp-cursor';
const LISTED = new Set([
    Meta.WindowType.NORMAL,
    Meta.WindowType.DIALOG,
    Meta.WindowType.MODAL_DIALOG,
    Meta.WindowType.UTILITY,
]);
// Mutter's DisplayConfig transform numbers, in Niri's names.
const TRANSFORMS = ['Normal', '90', '180', '270', 'Flipped', 'Flipped90', 'Flipped180', 'Flipped270'];

function invalid(message) {
    return new GLib.Error(Gio.DBusError, Gio.DBusError.INVALID_ARGS, message);
}

// The comm field can contain spaces and closing parentheses. Fields after it
// start at 3 (state), with ppid at 4 and starttime at 22.
function processInfo(pid) {
    const [, bytes] = GLib.file_get_contents(`/proc/${pid}/stat`);
    const stat = new TextDecoder().decode(bytes);
    const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
    if (!fields[19] || fields[0] === 'Z')
        throw invalid('HUD process unavailable');
    return {parent: Number(fields[1]), start: fields[19]};
}

function appId(window) {
    const app = Shell.WindowTracker.get_default().get_window_app(window);
    if (app && !app.is_window_backed())
        return app.get_id().replace(/\.desktop$/, '');
    return window.get_sandboxed_app_id() || window.get_gtk_application_id() || window.get_wm_class() || '';
}

export default class WispExtension extends Extension {
    enable() {
        this._transform = 'Normal';
        this._cancellable = new Gio.Cancellable();
        this._registeredHuds = new Map();
        this._authenticating = new Map();
        this._owners = Gio.DBus.session.signal_subscribe(BUS, BUS, 'NameOwnerChanged',
            BUS_PATH, null, Gio.DBusSignalFlags.NONE, (_bus, _sender, _path, _iface, _signal, params) => {
                const [name, , owner] = params.deepUnpack();
                if (!owner && name.startsWith(':'))
                    this._removeHud(name);
            });
        this._pending = new Map();
        this._overlays = new Map();
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, '/dev/wisp/Shell');
        this._created = global.display.connect('window-created', (_display, window) => this._watch(window));
        this._monitors = Main.layoutManager.connect('monitors-changed', () => {
            this._readTransform();
            for (const window of this._overlays.keys())
                this._fill(window);
        });
        this._readTransform();
        for (const actor of global.get_window_actors())
            this._watch(actor.meta_window);
    }

    disable() {
        this._dbus.unexport();
        this._dbus = null;
        this._cancellable.cancel();
        this._authenticating.clear();
        global.display.disconnect(this._created);
        Main.layoutManager.disconnect(this._monitors);
        Gio.DBus.session.signal_unsubscribe(this._owners);
        for (const key of this._registeredHuds.keys())
            this._removeHud(key);
        for (const window of this._pending.keys())
            this._forget(window);
        for (const window of this._overlays.keys())
            this._unpin(window);
    }

    _hudPinningSupported() {
        return typeof Meta.Window?.prototype?.set_type === 'function';
    }

    HudCapabilities() {
        return JSON.stringify({version: 1, hud_pinning_supported: this._hudPinningSupported()});
    }

    RegisterHudAsync([appId], invocation) {
        if (appId !== 'dev.wisp.Hud' && appId !== OVERLAY) {
            invocation.return_gerror(invalid('Unknown HUD app ID'));
            return;
        }
        this._authenticate(invocation, pid => this._register(invocation.get_sender(), pid, appId));
    }

    UnregisterHudAsync(_params, invocation) {
        this._removeHud(invocation.get_sender());
        invocation.return_value(null);
    }

    // Quickshell spawns gdbus directly. Its short-lived connection cannot own
    // the registration. Only a verified child may act for this Quickshell PID.
    RegisterHudParentAsync([appId, pid], invocation) {
        if (appId !== OVERLAY) {
            invocation.return_gerror(invalid('Only Quickshell may use a helper'));
            return;
        }
        this._authenticate(invocation, () => this._register(pid, pid, appId), pid);
    }

    UnregisterHudParentAsync([pid], invocation) {
        this._authenticate(invocation, () => this._removeHud(pid), pid);
    }

    _authenticate(invocation, action, parent = null) {
        const sender = invocation.get_sender();
        const cancellable = this._cancellable;
        // An unregister or disconnect can arrive before the PID lookup finishes.
        this._authenticating.set(sender, invocation);
        Gio.DBus.session.call(BUS, BUS_PATH, BUS, 'GetConnectionUnixProcessID',
            new GLib.Variant('(s)', [sender]), new GLib.VariantType('(u)'),
            Gio.DBusCallFlags.NONE, 1500, cancellable, (bus, result) => {
                try {
                    const [pid] = bus.call_finish(result).deepUnpack();
                    if (cancellable.is_cancelled() || !pid || this._authenticating.get(sender) !== invocation)
                        throw invalid('HUD caller unavailable');
                    if (parent !== null && (!parent || processInfo(pid).parent !== parent ||
                        !['qs', 'quickshell'].includes(GLib.path_get_basename(GLib.file_read_link(`/proc/${parent}/exe`)))))
                        throw invalid('Expected a direct child of Quickshell');
                    const reply = action(pid);
                    invocation.return_value(reply ?? null);
                } catch (e) {
                    invocation.return_gerror(invalid(`Cannot authenticate HUD: ${e.message}`));
                } finally {
                    if (this._authenticating.get(sender) === invocation)
                        this._authenticating.delete(sender);
                }
            });
    }

    _register(key, pid, appId) {
        const start = processInfo(pid).start;
        this._removeHud(key);
        const hud = {pid, appId, start, timeout: 0};
        this._registeredHuds.set(key, hud);
        // Bound a helper registration even if the client dies before mapping.
        if (typeof key === 'number') {
            hud.timeout = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 10, () => {
                hud.timeout = 0;
                this._removeHud(key);
                return GLib.SOURCE_REMOVE;
            });
        }
        for (const actor of global.get_window_actors())
            this._watch(actor.meta_window);
        return new GLib.Variant('(s)', [JSON.stringify({
            version: 1, pid, app_id: appId, hud_pinning_supported: this._hudPinningSupported(),
        })]);
    }

    _removeHud(key) {
        this._authenticating.delete(key);
        const hud = this._registeredHuds.get(key);
        if (!hud)
            return;
        this._registeredHuds.delete(key);
        if (hud.timeout)
            GLib.Source.remove(hud.timeout);
        for (const window of this._pending.keys()) {
            if (!this._hasHudPid(window))
                this._forget(window);
        }
        for (const window of this._overlays.keys()) {
            if (!this._isRegisteredHud(window))
                this._unpin(window);
        }
    }

    _hasHudPid(window) {
        return Array.from(this._registeredHuds.values()).some(hud => window.get_pid() === hud.pid);
    }

    _isRegisteredHud(window) {
        // X11 clients can set their own _NET_WM_PID.
        if (window.get_client_type() !== Meta.WindowClientType.WAYLAND)
            return false;
        for (const hud of this._registeredHuds.values()) {
            if (window.get_pid() !== hud.pid)
                continue;
            try {
                if (processInfo(hud.pid).start === hud.start &&
                    (appId(window) === hud.appId || (hud.appId === OVERLAY && window.get_title() === OVERLAY)))
                    return true;
            } catch {
                // An exited or unreadable process must never hide a window.
            }
        }
        return false;
    }

    listed() {
        return global.display.list_all_windows()
            .filter(window => LISTED.has(window.get_window_type()) && !this._isRegisteredHud(window));
    }

    _forget(window) {
        for (const id of this._pending.get(window) ?? [])
            window.disconnect(id);
        this._pending.delete(window);
    }

    // A new window may not have its title or app ID yet.
    _watch(window) {
        if (this._overlays.has(window))
            return;
        if (this._isRegisteredHud(window)) {
            this._forget(window);
            this._pin(window);
            return;
        }
        if (this._pending.has(window) || !this._hasHudPid(window))
            return;
        this._pending.set(window, [
            window.connect('notify::title', () => this._watch(window)),
            window.connect('notify::wm-class', () => this._watch(window)),
            window.connect('unmanaged', () => this._forget(window)),
        ]);
    }

    _unpin(window, unmanaged = false) {
        const {ids, type, above, sticky} = this._overlays.get(window);
        this._overlays.delete(window);
        for (const id of ids)
            window.disconnect(id);
        if (!unmanaged) {
            window.set_type(type);
            if (!above)
                window.unmake_above();
            if (!sticky)
                window.unstick();
        }
    }

    _pin(window) {
        if (typeof window.set_type !== 'function')
            return;
        const pid = window.get_pid();
        const helper = this._registeredHuds.get(pid);
        if (helper?.timeout) {
            GLib.Source.remove(helper.timeout);
            helper.timeout = 0;
        }
        const type = window.get_window_type();
        const above = window.is_above();
        const sticky = window.is_on_all_workspaces();
        window.set_type(Meta.WindowType.DOCK);
        const place = () => {
            window.make_above();
            window.stick();
            this._fill(window);
        };
        const release = unmanaged => {
            this._unpin(window, unmanaged);
            for (const [key, hud] of this._registeredHuds) {
                if (hud.pid === pid)
                    this._removeHud(key);
            }
        };
        const recheck = () => {
            if (!this._isRegisteredHud(window))
                release(false);
        };
        const ids = [
            window.connect('notify::title', recheck),
            window.connect('notify::wm-class', recheck),
            window.connect('unmanaged', () => release(true)),
        ];
        this._overlays.set(window, {ids, type, above, sticky});
        if (window.get_compositor_private()?.visible)
            place();
        else
            ids.push(window.connect('shown', place));
    }

    _fill(window) {
        const area = global.display.get_monitor_geometry(global.display.get_primary_monitor());
        window.move_resize_frame(false, area.x, area.y, area.width, area.height);
    }

    _readTransform() {
        Gio.DBus.session.call(
            'org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig',
            'org.gnome.Mutter.DisplayConfig', 'GetCurrentState', null, null,
            Gio.DBusCallFlags.NONE, -1, this._cancellable, (bus, result) => {
                try {
                    const [, , logical] = bus.call_finish(result).deepUnpack();
                    const primary = logical.find(monitor => monitor[4]);
                    this._transform = TRANSFORMS[primary?.[3] ?? 0] ?? 'Normal';
                } catch (e) {
                    if (!e.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED))
                        console.warn(`Wisp: cannot read the monitor transform: ${e.message}`);
                }
            });
    }

    Snapshot() {
        const display = global.display;
        const primary = display.get_primary_monitor();
        const area = display.get_monitor_geometry(primary);
        const active = global.workspace_manager.get_active_workspace_index() + 1;
        const focus = display.focus_window;
        const windows = this.listed().map(window => {
            const frame = window.get_frame_rect();
            const buffer = window.get_buffer_rect();
            const workspace = window.get_workspace();
            return {
                id: window.get_id(),
                pid: Math.max(0, window.get_pid()),
                app_id: appId(window),
                title: window.get_title() ?? '',
                is_focused: window === focus,
                workspace_id: window.is_on_all_workspaces() || !workspace ? active : workspace.index() + 1,
                layout: {
                    movable: window.allows_move(),
                    tile_pos_in_workspace_view: [frame.x - area.x, frame.y - area.y],
                    window_offset_in_tile: [0, 0],
                    window_size: [frame.width, frame.height],
                    // GTK 3 reports accessible positions relative to this, shadows included.
                    buffer_pos: [buffer.x - area.x, buffer.y - area.y],
                    buffer_size: [buffer.width, buffer.height],
                },
            };
        });
        return JSON.stringify({
            version: 1,
            hud_pinning: this._hudPinningSupported(),
            overview: Main.overview.visible,
            workspace: active,
            output: {
                x: area.x,
                y: area.y,
                width: area.width,
                height: area.height,
                scale: display.get_monitor_scale(primary),
                transform: this._transform,
            },
            outputs: display.get_n_monitors(),
            windows,
        });
    }

    FocusWindow(id) {
        const window = this.listed().find(w => w.get_id() === id);
        if (!window)
            throw invalid(`No window with id ${id}`);
        Main.activateWindow(window);
    }

    // Moves the top-left corner to a point in thousandths of the primary monitor, on screen.
    // A maximized or tiled window is restored first. That takes effect only once its app has
    // redrawn, so this returns false and the caller asks again.
    PlaceWindow(id, x, y) {
        const window = this.listed().find(w => w.get_id() === id);
        if (!window)
            throw invalid(`No window with id ${id}`);
        if (!window.allows_move())
            throw invalid('This window cannot be moved');
        if (window.maximized_horizontally || window.maximized_vertically) {
            // GNOME 49 dropped the flags argument.
            if (window.unmaximize.length)
                window.unmaximize(Meta.MaximizeFlags.BOTH);
            else
                window.unmaximize();
            return false;
        }
        const primary = global.display.get_primary_monitor();
        const monitor = global.display.get_monitor_geometry(primary);
        const area = window.get_work_area_for_monitor(primary);
        const frame = window.get_frame_rect();
        const at = (start, size, part) => start + Math.round(size * part / 1000);
        const fit = (point, start, room, size) => Math.max(start, Math.min(point, start + room - size));
        window.move_frame(true,
            fit(at(monitor.x, monitor.width, x), area.x, area.width, frame.width),
            fit(at(monitor.y, monitor.height, y), area.y, area.height, frame.height));
        return true;
    }

    FocusWorkspace(index) {
        const manager = global.workspace_manager;
        if (index < 1 || index > manager.get_n_workspaces())
            throw invalid(`No workspace ${index}; there are ${manager.get_n_workspaces()}`);
        manager.get_workspace_by_index(index - 1).activate(global.get_current_time());
    }
}

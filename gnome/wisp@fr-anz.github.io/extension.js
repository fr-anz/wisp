// Window list, focus and workspaces for Wisp on GNOME, plus pinning of the Wisp HUD.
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
    <method name="FocusWindow"><arg type="t" name="id" direction="in"/></method>
    <method name="FocusWorkspace"><arg type="u" name="index" direction="in"/></method>
  </interface>
</node>`;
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

function listed() {
    return global.display.list_all_windows()
        .filter(w => LISTED.has(w.get_window_type()) && w.get_title() !== OVERLAY);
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
        // Windows waiting for their first title, and pinned overlays, each with its signal ids.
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
        global.display.disconnect(this._created);
        Main.layoutManager.disconnect(this._monitors);
        for (const map of [this._pending, this._overlays]) {
            for (const [window, ids] of map) {
                for (const id of ids)
                    window.disconnect(id);
            }
            map.clear();
        }
    }

    // A new window has no title yet. Make the HUD a dock on its first title, before it is shown,
    // so it never takes focus. Mutter rejects stacking and geometry changes until the window is shown.
    _watch(window) {
        if (window.get_title() === OVERLAY) {
            this._pin(window);
            return;
        }
        if (window.get_title() !== null)
            return;
        const forget = () => {
            for (const id of this._pending.get(window))
                window.disconnect(id);
            this._pending.delete(window);
        };
        this._pending.set(window, [
            window.connect('notify::title', () => {
                forget();
                if (window.get_title() === OVERLAY)
                    this._pin(window);
            }),
            window.connect('unmanaged', forget),
        ]);
    }

    _pin(window) {
        window.set_type(Meta.WindowType.DOCK);
        const place = () => {
            window.make_above();
            window.stick();
            this._fill(window);
        };
        const ids = [
            window.connect('unmanaged', () => {
                for (const id of ids)
                    window.disconnect(id);
                this._overlays.delete(window);
            }),
        ];
        if (window.get_compositor_private()?.visible)
            place();
        else
            ids.push(window.connect('shown', place));
        this._overlays.set(window, ids);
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
        const windows = listed().map(window => {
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
        const window = listed().find(w => w.get_id() === id);
        if (!window)
            throw invalid(`No window with id ${id}`);
        Main.activateWindow(window);
    }

    FocusWorkspace(index) {
        const manager = global.workspace_manager;
        if (index < 1 || index > manager.get_n_workspaces())
            throw invalid(`No workspace ${index}; there are ${manager.get_n_workspaces()}`);
        manager.get_workspace_by_index(index - 1).activate(global.get_current_time());
    }
}

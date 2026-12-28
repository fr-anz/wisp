// SPDX-License-Identifier: MIT
// wispd appends one invocation with a private D-Bus destination, then unloads us.
function wispRequest(destination, method, argument) {
    const desktop = workspace.currentDesktop;
    const desktops = workspace.desktops;
    const current = desktops.indexOf(desktop) + 1;

    // KWin identifies windows with UUIDs. Keep 52 bits exactly representable
    // in JS, and reject collisions before sending an inventory or changing focus.
    function id(window) {
        const uuid = String(window.internalId).replace(/[{}-]/g, "");
        if (!/^[0-9a-f]{32}$/i.test(uuid)) throw Error();
        return parseInt(uuid.slice(-13), 16);
    }

    function app(window) {
        return String(window.desktopFileName || window.resourceClass || "");
    }

    function listed(window) {
        return window.managed && !window.desktopWindow && !window.dock &&
            !window.internal && !window.layerShell &&
            app(window) !== "wisp-cursor" && app(window) !== "dev.wisp.Hud" &&
            (window.onAllDesktops || window.desktops.indexOf(desktop) >= 0);
    }

    function Snapshot(windows) {
        const screen = workspace.activeScreen;
        const g = screen.geometry;
        if (!current || !workspace.screens.length) throw Error();
        return {
            version: 1, overview: false, workspace: current,
            output: {x: g.x, y: g.y, width: g.width, height: g.height,
                     scale: screen.devicePixelRatio, transform: "Normal"},
            outputs: workspace.screens.length,
            windows: windows.map(function (w) {
                const r = w.frameGeometry;
                return {
                    id: id(w), pid: Math.max(0, w.pid), app_id: app(w),
                    title: String(w.caption || ""), is_focused: w === workspace.activeWindow,
                    workspace_id: current,
                    layout: {tile_pos_in_workspace_view: [r.x - g.x, r.y - g.y],
                             window_offset_in_tile: [0, 0], window_size: [r.width, r.height]}
                };
            })
        };
    }

    function FocusWindow(windows) {
        const window = windows.find(w => id(w) === argument);
        if (!window) throw Error();
        workspace.activeWindow = window;
        if (workspace.activeWindow !== window) throw Error();
    }

    function FocusWorkspace() {
        const target = desktops[argument - 1];
        if (!target) throw Error();
        workspace.currentDesktop = target;
        if (workspace.currentDesktop !== target) throw Error();
    }

    let result;
    try {
        const windows = workspace.windowList().filter(listed);
        if (new Set(windows.map(id)).size !== windows.length) throw Error();
        if (method === "Snapshot") result = Snapshot(windows);
        else if (method === "FocusWindow") FocusWindow(windows);
        else if (method === "FocusWorkspace") FocusWorkspace();
        else throw Error();
        if (!result) result = {version: 1, success: true};
    } catch (error) {
        result = {version: 1, success: false};
    }
    callDBus(destination, "/dev/wisp/KWin", "dev.wisp.KWin", "Reply", JSON.stringify(result));
}

import QtQuick

// Wisp's animated body. Choose a pose and direction; springs do the rest.
Item {
    id: root
    implicitWidth: 104
    implicitHeight: 104
    property string pose: "hold"       // a key of `poses`
    property string emotion: ""        // a key of `faces`; empty uses the pose's own
    property string direction: ""      // N NE E SE S SW W NW; empty rests, turned slightly left
    property bool pointing: false      // reach for the tip
    property bool still: false         // one fixed pose, for screen comparisons
    property bool reducedMotion: false
    property bool active: true         // stops the clock when the window is hidden
    property bool paused: false        // freezes the current frame
    property real strike: 0            // 0..1 while pressing
    property real level: 0             // microphone, 0..1
    property color color: "#6ce5b5"

    // The tip never moves inside the item, whatever the body does.
    readonly property point tip: Qt.point(width * 0.18, height * 0.195)
    readonly property bool animating: active && !still && !reducedMotion
    readonly property var bands: shades(color)
    readonly property color accent: Qt.colorEqual(bands[4], "#eef6f2") ? bands[3] : color // readable on dark surfaces

    // eyes: mode, width, height, gaze x, gaze y, brow slant, second eye width and height
    readonly property var faces: ({
        neutral:   [0, 0.098, 0.160, 0, 0, 0, 1, 1],
        curious:   [0, 0.122, 0.190, 0, 0.03, 0, 1, 1],
        surprised: [0, 0.140, 0.150, 0, 0.05, 0, 1, 1],
        focused:   [0, 0.122, 0.165, 0, 0, 0.05, 1, 1],
        worried:   [0, 0.116, 0.170, 0, 0, -0.75, 1, 1],
        confused:  [0, 0.130, 0.195, 0, 0.02, 0, 0.72, 0.5],
        happy:     [1, 0.1, 0.1, 0, 0, 0, 1, 1],
        sleepy:    [2, 0.1, 0.1, 0, -0.04, 0, 1, 1],
        hurt:      [3, 0.1, 0.1, 0, 0, 0, 1, 1]
    })
    // Each pose gets seconds since it began. a and b are the hands, in body space.
    readonly property var poses: ({
        hold:         t => ({ face: "neutral" }),
        // One hop, a glance and a blink, all settled within two seconds.
        idle:         t => ({ face: "neutral", hover: t < 1.4 ? 0.07 * Math.sin(t * Math.PI / 1.4) ** 2 : 0,
                              gaze: [t > 0.3 && t < 1.2 ? 0.05 : 0, 0], blink: t > 1.3 && t < 1.42 ? 1 : 0 }),
        fly:          t => ({ face: "focused", squash: 0.10, pitch: 0.22, b: [0.62, 0.50, -0.20] }),
        press:        t => ({ face: "focused", b: [0.70, 0.62, 0.10] }),
        rightPress:   t => ({ face: "curious", roll: 0.20, b: [0.74, 0.86, 0.20] }),
        drag:         t => ({ face: "focused", squash: -0.08, roll: 0.10, b: [0.50, 0.62, 0.52] }),
        scroll:       t => ({ face: "curious", squash: 0.12 * Math.sin(t * 16), b: [0.74, 0.60 + 0.22 * Math.sin(t * 16), 0.30] }),
        listening:    t => ({ face: "curious", roll: 0.20, hover: 0.04 * Math.sin(t * 2.4), squash: 0.03 + 0.24 * level,
                              a: [-0.60, 1.12, 0.22], b: [0.70, 0.44 + 0.03 * Math.sin(t * 2.4), 0.34] }),
        transcribing: t => ({ face: "focused", pitch: 0.12, hover: 0.02 * Math.sin(t * 5),
                              a: [-0.46, 0.44 + 0.11 * Math.sin(t * 14), 0.68], b: [0.50, 0.44 - 0.11 * Math.sin(t * 14), 0.66] }),
        thinking:     t => ({ face: "confused", roll: -0.16 + 0.10 * Math.sin(t * 1.9), hover: 0.05 * Math.sin(t * 2.6),
                              gaze: [0.05 * Math.sin(t * 1.3), 0.05], a: [-0.70, 0.60, 0.30], b: [0.30, 0.34, 0.74] }),
        waiting:      t => ({ face: "sleepy", squash: -0.07 + 0.03 * Math.sin(t * 1.6), hover: -0.05, pitch: 0.14,
                              a: [-0.62, 0.36, 0.36], b: [0.60, 0.32, 0.38] }),
        launch:       t => ({ face: "surprised", squash: 0.12, hover: 0.10 * Math.abs(Math.sin(t * 6)),
                              a: [-0.72, 1.14, 0.20], b: [0.76, 1.10, 0.10] }),
        done:         t => ({ face: "happy", hover: 0.16 * Math.abs(Math.sin(t * 7)) * Math.exp(-t * 1.6),
                              roll: 0.12 * Math.sin(t * 7) * Math.exp(-t) + 0.05, squash: 0.05,
                              a: [-0.72, 1.12, 0.20], b: [0.76, 1.08, 0.10] }),
        error:        t => ({ face: "hurt", roll: -0.12 + 0.16 * Math.sin(t * 26) * Math.exp(-t * 4), squash: -0.10, hover: -0.05,
                              a: [-0.66, 0.36, 0.40], b: [0.62, 0.30, 0.42] })
    })

    // Yaw, squash, hover, pitch, roll, tail, lunge, pointing, hands, eye size, gaze, brow, second eye.
    property var now: []
    property var speed: []
    property real began: 0
    property real clock: 0
    readonly property var rate:   [34, 30, 20, 26, 24, 16, 46, 46, 24, 24, 24, 24, 24, 24, 40, 40, 30, 30, 40, 40, 40]
    readonly property var damping: [0.75, 0.42, 0.6, 0.6, 0.42, 0.3, 0.7, 1, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.7, 0.7, 0.8, 0.8, 1, 1, 1]
    readonly property var held: goal("hold", 0)
    readonly property string face: still ? "neutral" : emotion || poses[pose](0).face
    readonly property var shown: still ? held : reducedMotion ? goal(pose, 0) : now

    function yaw(name) {
        const turn = (({ S: 0, SE: 1, E: 2, NE: 3, N: 4, SW: -1, W: -2, NW: -3 })[name] ?? -0.6) * Math.PI / 4
        // Turns pass the face. Straight up is reached from the nearer side.
        return name === "N" && now.length && now[0] < 0 ? -turn : turn
    }
    function goal(name, t) {
        const p = poses[name](t), f = faces[name === "hold" ? "neutral" : emotion || p.face]
        const a = p.a || [-0.72, 0.80, 0.30], b = p.b || [0.70, 0.46, 0.32], look = p.gaze || [0, 0]
        const press = name === "hold" ? 0 : strike
        return [yaw(name === "hold" ? "" : direction), (p.squash || 0) - 0.20 * press, p.hover || 0, p.pitch || 0,
            p.roll || 0, 0, 0.05 * press, pointing ? 1 : 0, ...a, ...b, f[1], f[2] * (1 - 0.9 * (p.blink || 0)), f[3] + look[0], f[4] + look[1], f[5], f[6], f[7]]
    }
    function step(dt) {
        clock += dt
        const to = goal(pose, clock - began), x = now.slice(), v = speed.slice()
        to[5] = Math.max(-0.2, Math.min(0.2, -v[0] * 0.02)) + 0.06 * Math.sin(clock * 3)
        const n = Math.max(1, Math.ceil(dt * 240)), h = dt / n
        for (let i = 0; i < x.length; ++i) {
            const w = rate[i], c = 2 * damping[i] * w
            for (let k = 0; k < n; ++k) {
                v[i] = (v[i] + w * w * h * (to[i] - x[i])) / (1 + c * h)
                x[i] += v[i] * h
            }
        }
        x[1] = Math.max(-0.3, Math.min(0.35, x[1]))
        x[5] = Math.max(-0.28, Math.min(0.28, x[5]))
        speed = v
        now = x
    }
    function settle() {
        now = goal(still ? "hold" : pose, 0)
        speed = now.map(() => 0)
    }
    function restart() { began = clock }
    onPoseChanged: restart()
    onAnimatingChanged: if (!animating) settle()
    Component.onCompleted: settle()
    FrameAnimation { running: root.animating && !root.paused; onTriggered: root.step(Math.min(frameTime, 0.05)) }

    // Three flat bands and two outlines from any colour.
    function shades(c) {
        if (Qt.colorEqual(c, "#6ce5b5"))
            return ["#6ce5b5", "#199781", "#115655", "#e8fdf5", "#0c1f17", "#eef6f2"]
        const mix = (to, t) => Qt.rgba(c.r + (to - c.r) * t, c.g + (to - c.g) * t, c.b + (to - c.b) * t, 1)
        const lum = 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
        if (lum < 0.22) return [mix(1, 0.2), mix(1, 0.05), mix(0, 0.5), mix(1, 0.8), "#eef6f2", "#0c1f17"]
        if (lum > 0.78) return [c, mix(0.35, 0.38), mix(0.2, 0.62), "#ffffff", "#0c1f17", "#ffffff"]
        return [c, mix(0.04, 0.36), mix(0.04, 0.62), mix(1, 0.78), "#0c1f17", "#eef6f2"]
    }

    ShaderEffect {
        anchors.fill: parent
        fragmentShader: "wisp.frag.qsb"
        readonly property var s: root.shown
        readonly property var f: root.faces[root.face]
        property real yaw: s[0]
        property real eyeMode: f[0]
        property real pixels: width * Screen.devicePixelRatio
        property vector4d body: Qt.vector4d(s[1], s[2], s[3], s[4])
        property vector4d motion: Qt.vector4d(s[5], s[6], s[7], s[18])
        property vector4d handA: Qt.vector4d(s[8], s[9], s[10], 0)
        property vector4d handB: Qt.vector4d(s[11], s[12], s[13], 0)
        property vector4d eyes: Qt.vector4d(s[14], s[15], s[16], s[17])
        property vector4d eyeRatio: Qt.vector4d(s[19], s[20], 0, 0)
        property vector4d tip: Qt.vector4d(root.tip.x / root.width, root.tip.y / root.height, 0, 0)
        property color lit: root.bands[0]
        property color mid: root.bands[1]
        property color shade: root.bands[2]
        property color shine: root.bands[3]
        property color ink: root.bands[4]
        property color rim: root.bands[5]
    }
}

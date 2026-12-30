//! Event-driven overlay. Coordinates and input regions are in logical pixels.
//! Call tick with elapsed seconds, including time slept between idle deadlines.
use crate::avatar::{Avatar, Direction, Motion, Pose, SIZE, TIP};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};
use wisp_protocol::ControlState;

pub type Point = [f32; 2];
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}
impl HitRect {
    pub fn overlaps(self, other: Self) -> bool {
        self.x < other.x + other.width
            && self.x + self.width > other.x
            && self.y < other.y + other.height
            && self.y + self.height > other.y
    }

    fn padded(self, gap: f32) -> Self {
        Self {
            x: self.x - gap,
            y: self.y - gap,
            width: self.width + gap * 2.,
            height: self.height + gap * 2.,
        }
    }
}
/// Ellipse inscribed in a logical rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitRegion(pub HitRect);
impl HitRegion {
    pub fn contains(self, x: f32, y: f32) -> bool {
        let r = self.0;
        ((x - r.x) * 2. / r.width - 1.).powi(2) + ((y - r.y) * 2. / r.height - 1.).powi(2) <= 1.
    }
    /// Integer rectangles suitable for wl_region.add, testing pixel centers.
    pub fn rows(self) -> impl Iterator<Item = (i32, i32, i32, i32)> {
        let r = self.0;
        (r.y.floor() as i32..(r.y + r.height).ceil() as i32).filter_map(move |y| {
            let dy = (y as f32 + 0.5 - r.y) * 2. / r.height - 1.;
            let dx = (1. - dy * dy).max(0.).sqrt() * r.width / 2.;
            let cx = r.x + r.width / 2. - 0.5;
            let x = (cx - dx).ceil() as i32;
            let end = (cx + dx).floor() as i32 + 1;
            (dy.abs() <= 1. && end > x).then_some((x, y, end - x, 1))
        })
    }
}
/// Rounded pill matching the visible close button.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitPill(pub HitRect);
impl HitPill {
    pub fn contains(self, x: f32, y: f32) -> bool {
        let r = self.0;
        let radius = r.height.min(r.width) / 2.;
        let center_x = x.clamp(r.x + radius, r.x + r.width - radius);
        (x - center_x).powi(2) + (y - (r.y + r.height / 2.)).powi(2) <= radius.powi(2)
    }

    pub fn rows(self) -> impl Iterator<Item = (i32, i32, i32, i32)> {
        let r = self.0;
        let radius = r.height.min(r.width) / 2.;
        (r.y.floor() as i32..(r.y + r.height).ceil() as i32).filter_map(move |y| {
            let dy = y as f32 + 0.5 - (r.y + r.height / 2.);
            let dx = (radius * radius - dy * dy).max(0.).sqrt();
            let x = (r.x + radius - dx - 0.5).ceil() as i32;
            let end = (r.x + r.width - radius + dx - 0.5).floor() as i32 + 1;
            (dy.abs() <= radius && end > x).then_some((x, y, end - x, 1))
        })
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InputRegions {
    pub stop: Option<HitRegion>,
    pub grip: Option<HitRegion>,
    pub close: Option<HitPill>,
}

pub fn position_path() -> Option<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|p| p.join("wisp/mascot-position"))
}
pub fn load_position(path: &Path) -> io::Result<Point> {
    let text = wisp_protocol::read_settings(path)?;
    let mut parts = text.split_whitespace();
    let mut point = [0.; 2];
    for x in &mut point {
        *x = parts
            .next()
            .and_then(|v| v.parse().ok())
            .filter(|v| (0.0..=1000.).contains(v))
            .ok_or_else(|| io::Error::other("invalid mascot position"))?
    }
    Ok(point)
}
pub fn save_position(path: &Path, [x, y]: Point) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    // Match the old toFixed(1) tie-breaking for positive coordinates.
    let [x, y] = [x, y].map(|value| (f64::from(value) * 10.).round() / 10.);
    writeln!(file, "{x:.1} {y:.1}")
}
#[derive(Clone, Copy)]
struct Flight {
    start: Point,
    target: Point,
    end: Option<Point>,
    press: bool,
    twice: bool,
    right: bool,
    elapsed: f32,
}
impl Flight {
    fn gliding(self) -> bool {
        self.elapsed < if self.end.is_some() { 0.565 } else { 0.180 }
    }
    fn tapping(self) -> bool {
        self.press && (0.180..0.580).contains(&self.elapsed)
    }
    fn drag(self) -> f32 {
        ((self.elapsed - 0.245) / 0.320).clamp(0., 1.)
    }
    fn strike(self) -> f32 {
        if !self.tapping() {
            return 0.;
        }
        let t = self.elapsed - 0.180;
        let (t, rise, fall) = if self.twice {
            (t % 0.140, 0.045, 0.095)
        } else {
            (t, 0.070, 0.210)
        };
        if self.twice && self.elapsed >= 0.460 {
            0.
        } else if t < rise {
            t / rise
        } else {
            (1. - (t - rise) / fall).max(0.).powi(3)
        }
    }
}
struct Grip {
    offset: Point,
    last: Point,
    age: f32,
    lean: Point,
}
pub struct HudState {
    pub avatar: Avatar,
    pub control: ControlState,
    pub connected: bool,
    pub listening: bool,
    pub gnome: bool,
    pub reduced_motion: bool,
    /// Repeat the idle gesture every few seconds. Off when each frame is drawn on the CPU.
    pub fidgets: bool,
    pub stop_hover: bool,
    pub show_heard: bool,
    heard: String,
    heard_left: f32,
    /// Acknowledge only after this frame has been presented. Remains set until a new control event.
    pub freeze_requested: Option<(u64, u64)>,
    pub width: f32,
    pub height: f32,
    pub rest: Point,
    pub level: f32,
    pub trail: Vec<Point>,
    position: Point,
    flight: Option<Flight>,
    grip: Option<Grip>,
    landing: f32,
    dismiss: f32,
    /// Seconds left to choose Close mascot after a right-click.
    menu: f32,
    idle_time: f32,
    level_from: f32,
    level_age: f32,
    level_target: f32,
}
impl HudState {
    pub fn new(width: u32, height: u32) -> Self {
        let rest = [920., 905.];
        Self {
            avatar: Avatar::default(),
            control: ControlState::idle(0),
            connected: false,
            listening: false,
            gnome: env::var("XDG_CURRENT_DESKTOP").is_ok_and(|v| v.contains("GNOME")),
            reduced_motion: env::var("WISP_REDUCED_MOTION").as_deref() == Ok("1"),
            fidgets: true,
            stop_hover: false,
            show_heard: false,
            heard: String::new(),
            heard_left: 0.,
            freeze_requested: None,
            width: width.max(1) as f32,
            height: height.max(1) as f32,
            rest,
            position: rest,
            level: 0.,
            trail: vec![],
            flight: None,
            grip: None,
            landing: 0.,
            dismiss: 0.,
            menu: 0.,
            idle_time: 0.,
            level_from: 0.,
            level_age: 0.,
            level_target: 0.,
        }
    }
    /// Restore the per-user home before the first frame.
    pub fn load_home(&mut self) -> io::Result<()> {
        if let Some(path) = position_path() {
            match load_position(&path) {
                Ok(p) => self.settle(p),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    pub fn save_home(&self) -> io::Result<()> {
        if let Some(path) = position_path() {
            save_position(&path, self.rest)?
        }
        Ok(())
    }
    /// Call on startup and on changes to the color file in the Wisp config directory.
    pub fn reload_color(&mut self, config_dir: &Path) -> anyhow::Result<bool> {
        let hex = wisp_protocol::mascot_color(config_dir, None)?;
        let [_, r, g, b] = u32::from_str_radix(&hex[1..], 16)?.to_be_bytes();
        let changed = self.avatar.color != [r, g, b];
        self.avatar.color = [r, g, b];
        Ok(changed)
    }
    /// Invalid settings fail closed, including when replacing a previously valid file.
    pub fn reload_show_heard(&mut self, config_dir: &Path) -> anyhow::Result<()> {
        use crate::app_backend::{Toggle, read_toggle};
        let result = read_toggle(config_dir, Toggle::ShowHeard);
        let enabled = result.as_ref().is_ok_and(|show| *show);
        if enabled != self.show_heard {
            self.show_heard = enabled;
            if enabled {
                self.remember_heard();
            } else {
                self.clear_heard();
            }
        }
        result.map(|_| ())
    }
    fn clear_heard(&mut self) {
        self.heard.clear();
        self.heard_left = 0.;
    }
    fn remember_heard(&mut self) {
        self.heard.clone_from(&self.control.heard);
        // Slow reading (~110 words/minute) plus three seconds to reach Stop.
        self.heard_left = if self.heard.is_empty() {
            0.
        } else {
            (3. + self.heard.chars().count() as f32 * 0.09).clamp(6., 14.)
        };
    }
    pub fn heard(&self) -> Option<&str> {
        (self.show_heard
            && self.shown()
            && !self.recording()
            && self.freeze_requested.is_none()
            && self.heard_left > 0.
            && !self.heard.is_empty())
        .then_some(self.heard.as_str())
    }
    /// The box the mascot is drawn in.
    pub fn sprite(&self) -> HitRect {
        let [x, y] = self.tip();
        HitRect {
            x: x - SIZE * TIP[0],
            y: y - SIZE * TIP[1],
            width: SIZE,
            height: SIZE,
        }
    }
    /// Candidates start from the pill and screen. The mascot, input regions and the whole
    /// action path only rule candidates out.
    pub fn heard_rect(
        &self,
        pill: HitRect,
        width: f32,
        height: f32,
        reply: Option<HitRect>,
    ) -> Option<HitRect> {
        let margin = 8.;
        if width <= 0.
            || height <= 0.
            || width + 2. * margin > self.width
            || height + 2. * margin > self.height
        {
            return None;
        }
        let mut target: Option<HitRect> = None;
        for point in &self.control.points {
            let [x, y] = self.pixels(point.map(|v| v as f32));
            target = Some(target.map_or(
                HitRect {
                    x,
                    y,
                    width: 0.,
                    height: 0.,
                },
                |r| HitRect {
                    x: r.x.min(x),
                    y: r.y.min(y),
                    width: (r.x + r.width).max(x) - r.x.min(x),
                    height: (r.y + r.height).max(y) - r.y.min(y),
                },
            ));
        }
        let grip = self
            .input_regions(pill)
            .grip
            .map(|grip| grip.0.padded(margin));
        let mascot = self.sprite();
        let right = self.width - width - margin;
        let bottom = self.height - height - margin;
        let centered_x = pill.x + (pill.width - width) / 2.;
        let centered_y = pill.y + (pill.height - height) / 2.;
        [
            [centered_x, pill.y - height - margin],
            [centered_x, pill.y + pill.height + margin],
            [pill.x - width - margin, centered_y],
            [pill.x + pill.width + margin, centered_y],
            [margin, margin],
            [right, margin],
            [margin, bottom],
            [right, bottom],
        ]
        .into_iter()
        .map(|[x, y]| HitRect {
            x: x.clamp(margin, right).round(),
            y: y.clamp(margin, bottom).round(),
            width,
            height,
        })
        .find(|r| {
            !r.overlaps(pill.padded(margin))
                && reply.is_none_or(|reply| !r.overlaps(reply.padded(margin)))
                && grip.is_none_or(|grip| !r.overlaps(grip))
                && !r.overlaps(mascot)
                && target.is_none_or(|target| !r.overlaps(target.padded(24.)))
        })
    }
    /// Capture frames freeze; the first transcript frame only needs an ordered commit.
    pub fn frame_requested(&self) -> Option<(u64, u64)> {
        self.freeze_requested.or_else(|| {
            (!self.control.active
                && self.control.phase == "thinking"
                && !self.control.heard.is_empty()
                && (!self.show_heard || self.heard().is_some()))
            .then_some((self.control.seq, self.control.seq))
        })
    }
    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width.max(1) as f32;
        self.height = height.max(1) as f32;
        self.trail.clear()
    }
    pub fn shown(&self) -> bool {
        self.connected || self.listening
    }
    pub fn controlling(&self) -> bool {
        self.control.active
    }
    pub fn recording(&self) -> bool {
        self.listening || self.control.phase == "listening"
    }
    pub fn thinking(&self) -> bool {
        matches!(self.control.phase.as_str(), "thinking" | "observing")
    }
    pub fn finished(&self) -> bool {
        matches!(self.control.phase.as_str(), "done" | "error")
    }
    pub fn busy(&self) -> bool {
        self.controlling()
            || self.recording()
            || matches!(
                self.control.phase.as_str(),
                "thinking" | "transcribing" | "permission"
            )
    }
    pub fn idle(&self) -> bool {
        self.connected && !self.busy() && !(self.finished() && self.dismiss > 0.)
    }
    pub fn action(&self) -> &str {
        if self.control.phase == "acting" {
            self.control.action.split(' ').next().unwrap_or("")
        } else {
            ""
        }
    }
    pub fn activity(&self) -> &str {
        if self.menu_open() {
            return "Close mascot";
        }
        if self.recording() {
            return "Listening";
        }
        if self.thinking() {
            return "Thinking";
        }
        match self.control.phase.as_str() {
            "permission" => &self.control.action,
            "transcribing" => "Transcribing",
            "done" => "Done",
            "error" => "Error",
            "acting" => match self.action() {
                "Click" => "Clicking",
                "Double-click" => "Double-clicking",
                "Right-click" => "Right-clicking",
                "Middle-click" => "Middle-clicking",
                "Move" => "Moving",
                "Drag" => "Dragging",
                "Scroll" => "Scrolling",
                "Type" | "Key" => "Typing",
                "Launch" => "Opening",
                "Focus" => "Focusing",
                "Workspace" => "Switching",
                _ => "Waiting",
            },
            _ => "Waiting",
        }
    }
    pub fn still(&self) -> bool {
        self.freeze_requested.is_some()
            || self.flight.is_none()
                && (self.control.phase == "observing"
                    || self.control.phase == "acting"
                        && self.control.points.is_empty()
                        && self.action() != "Launch")
    }
    pub fn grip_ready(&self) -> bool {
        self.connected && !self.busy() && self.flight.is_none() && !self.still()
    }
    pub fn menu_open(&self) -> bool {
        self.menu > 0.
    }
    /// Offered only at rest, so the mascot cannot take Stop away from a running task.
    fn menu_ready(&self) -> bool {
        self.idle() && self.grip_ready() && !self.held()
    }
    pub fn toggle_menu(&mut self) {
        self.menu = if self.menu_ready() && !self.menu_open() {
            5.
        } else {
            0.
        }
    }
    pub fn held(&self) -> bool {
        self.grip.is_some()
    }
    pub fn toast_visible(&self) -> bool {
        !self.gliding() && self.finished() && !self.control.reply.is_empty() && self.dismiss > 0.
    }
    pub fn pill_visible(&self) -> bool {
        self.menu_open() || !self.idle() && (!self.finished() || self.control.reply.is_empty())
    }
    pub fn gliding(&self) -> bool {
        self.flight.is_some_and(Flight::gliding)
    }
    pub fn needs_redraw(&self) -> bool {
        self.shown()
            && !self.still()
            && (self.flight.is_some()
                || self.level != self.level_target
                || (!self.reduced_motion
                    && (!self.idle() || self.idle_time < 2.4 || self.held() || self.landing > 0.)))
    }
    /// Time in seconds until the next timer event when no frame callbacks are needed.
    pub fn next_wakeup(&self) -> Option<f32> {
        if !self.shown() || self.freeze_requested.is_some() {
            return None;
        }
        let ordinary = if self.still() {
            None
        } else if self.menu_open() {
            Some(self.menu)
        } else if self.idle() && self.fidgets && !self.reduced_motion {
            Some(9. - self.idle_time)
        } else if self.finished() && self.dismiss > 0. {
            Some(self.dismiss)
        } else {
            None
        };
        let heard = (self.show_heard && self.heard_left > 0.).then_some(self.heard_left);
        match (ordinary, heard) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    fn pixels(&self, [u, v]: Point) -> Point {
        [u * self.width / 1000., v * self.height / 1000.]
    }
    fn normalized(&self, [x, y]: Point) -> Point {
        [x * 1000. / self.width, y * 1000. / self.height]
    }
    fn location(&self, f: Flight) -> Point {
        let travel = if self.reduced_motion {
            1.
        } else {
            1. - (1. - f.elapsed / 0.18).max(0.).powi(3)
        };
        let end = f.end.unwrap_or(f.target);
        let mut point = self.pixels(std::array::from_fn(|i| {
            f.start[i] + (f.target[i] - f.start[i]) * travel + (end[i] - f.target[i]) * f.drag()
        }));
        point[1] -= 4.
            * travel
            * (1. - travel)
            * 48_f32
                .min((f.target[0] - f.start[0]).abs() / 10.)
                .min(point[1]);
        point
    }
    pub fn tip(&self) -> Point {
        self.flight
            .map_or_else(|| self.pixels(self.position), |f| self.location(f))
    }
    pub fn arrow(&self) -> Option<[Point; 2]> {
        let f = self.flight?;
        (f.gliding() && f.elapsed >= 0.18).then_some([self.pixels(f.target), self.pixels(f.end?)])
    }
    pub fn ripple(&self) -> Option<(Point, f32, f32)> {
        let f = self.flight.filter(|f| f.tapping())?;
        let opacity = 1. - (f.elapsed - 0.18) / 0.4;
        Some((self.pixels(f.target), 1. - 0.85 * opacity.powi(3), opacity))
    }
    fn heading(&self) -> Direction {
        use Direction::*;
        let Some(f) = self.flight.filter(|f| f.gliding()) else {
            return Rest;
        };
        let (a, b) = if f.elapsed < 0.18 {
            (f.start, f.target)
        } else {
            (f.target, f.end.unwrap_or(f.target))
        };
        let [x, y] = self.pixels([b[0] - a[0], b[1] - a[1]]);
        if self.reduced_motion || x.hypot(y) < 24. {
            return Rest;
        }
        [E, SE, S, SW, W, NW, N, NE]
            [((y.atan2(x) * 4. / std::f32::consts::PI + 0.5).floor() as i32).rem_euclid(8) as usize]
    }
    pub fn pose(&self) -> Pose {
        use Pose::*;
        if let Some(g) = &self.grip {
            return if g.age < 0.26 { Grabbed } else { Dragged };
        }
        if let Some(f) = self.flight {
            if f.gliding() {
                return if f.end.is_some() && f.drag() > 0. {
                    Drag
                } else {
                    Fly
                };
            }
            if f.tapping() {
                return if f.right { RightPress } else { Press };
            }
        }
        if self.landing > 0. && !self.busy() {
            return Dropped;
        }
        if self.idle() {
            return Idle;
        }
        if self.recording() {
            return Listening;
        }
        match self.action() {
            "Launch" => Launch,
            "Scroll" => Scroll,
            "" => match self.control.phase.as_str() {
                "transcribing" => Transcribing,
                "thinking" => Thinking,
                "done" => Done,
                "error" => Error,
                "waiting" => Waiting,
                _ => Hold,
            },
            _ => Press,
        }
    }
    fn motion(&self) -> Motion {
        let [drag_x, drag_y] = self.grip.as_ref().map_or([0.; 2], |g| g.lean);
        Motion {
            pose: self.pose(),
            still: self.still(),
            reduced_motion: self.reduced_motion,
            direction: self.heading(),
            level: self.level,
            strike: self.flight.map_or(0., Flight::strike),
            drag_x,
            drag_y,
            pointing: self.position != self.rest
                && (self.flight.is_some()
                    || self.still()
                    || !matches!(self.action(), "" | "Launch")),
            emotion: None,
        }
    }
    fn fly(&mut self, target: Point, end: Option<Point>, press: bool) {
        let start = self.normalized(self.tip());
        self.flight = Some(Flight {
            start,
            target,
            end,
            press,
            twice: self.action() == "Double-click",
            right: self.action() == "Right-click",
            elapsed: 0.,
        });
        self.position = end.unwrap_or(target);
        self.trail.clear();
        if !self.reduced_motion {
            self.trail.push(self.tip())
        }
    }
    pub fn settle(&mut self, rest: Point) {
        self.rest = rest;
        self.position = rest;
        self.flight = None;
        self.trail.clear()
    }
    pub fn disconnect(&mut self) {
        self.connected = false;
        self.control = ControlState::idle(0);
        self.freeze_requested = None;
        self.clear_heard();
        self.settle(self.rest);
        self.tick(0.)
    }
    pub fn set_listening(&mut self, value: bool) {
        if value && !self.listening {
            self.clear_heard();
        }
        self.listening = value;
        self.tick(0.)
    }
    pub fn update(&mut self, event: ControlState) {
        if self.connected && event.seq == self.control.seq {
            return;
        }
        let new_heard = !event.heard.is_empty() && event.heard != self.control.heard;
        if event.phase == "listening"
            || event.heard.is_empty()
                && (event.active || matches!(event.phase.as_str(), "thinking" | "transcribing"))
        {
            self.clear_heard();
        }
        self.connected = true;
        self.freeze_requested =
            (event.freeze_epoch != 0).then_some((event.freeze_epoch, event.seq));
        self.control = event;
        if self.show_heard && new_heard && self.control.phase != "listening" {
            self.remember_heard();
        }
        if self.finished() {
            self.dismiss = 5.5;
            self.fly(self.rest, None, false)
        } else if self.control.phase == "acting" && !self.control.points.is_empty() {
            let point = |p: [u32; 2]| p.map(|x| x as f32);
            self.fly(
                point(self.control.points[0]),
                self.control.points.get(1).copied().map(point),
                self.action() != "Move",
            )
        } else if self.control.phase == "idle" && self.position != self.rest {
            self.fly(self.rest, None, false)
        } else if self.control.phase == "listening" {
            self.settle(self.rest)
        }
        self.tick(0.);
    }
    pub fn begin_drag(&mut self, x: f32, y: f32) -> bool {
        if !self.grip_ready() {
            return false;
        }
        let last = self.tip();
        self.landing = 0.;
        self.grip = Some(Grip {
            offset: [x - last[0], y - last[1]],
            last,
            age: 0.,
            lean: [0.; 2],
        });
        self.tick(0.);
        true
    }
    pub fn drag_to(&mut self, x: f32, y: f32) {
        if let Some(g) = &self.grip {
            let x = (x - g.offset[0]).min(self.width - 70.).max(8.);
            let y = (y - g.offset[1])
                .min(self.height - 70.)
                .max(if self.gnome { 38. } else { 8. });
            self.settle(self.normalized([x, y]));
        }
    }
    /// Returns the new home for the event loop to persist with save_position.
    pub fn end_drag(&mut self) -> Option<Point> {
        self.grip.take()?;
        self.landing = 1.;
        self.avatar.step(self.motion(), 0.);
        Some(self.rest)
    }
    pub fn tick(&mut self, dt: f32) {
        let dt = dt.max(0.);
        // Captures omit the transcript entirely. Pause its reading allowance while hidden.
        if self.freeze_requested.is_none() {
            self.heard_left = (self.heard_left - dt).max(0.);
        }
        if self.freeze_requested.is_some() {
            self.flight = None;
            self.trail.clear()
        }
        if !self.grip_ready() {
            self.end_drag();
        }
        if !self.busy() {
            self.stop_hover = false
        }
        self.menu = if self.menu_ready() {
            (self.menu - dt).max(0.)
        } else {
            0.
        };
        if !self.shown() {
            self.avatar.settle(Motion::default());
            self.idle_time = 0.;
            return;
        }
        let was_idle = self.idle();
        self.dismiss = (self.dismiss - dt).max(0.);
        self.landing = (self.landing - dt).max(0.);
        if let Some(mut f) = self.flight {
            let previous = f.elapsed;
            f.elapsed += dt;
            if f.gliding() && !self.reduced_motion {
                let last = (f.elapsed / 0.016) as usize;
                for i in ((previous / 0.016) as usize + 1)..=last {
                    self.trail.push(self.location(Flight {
                        elapsed: i as f32 * 0.016,
                        ..f
                    }));
                    if self.trail.len() > 14 {
                        self.trail.remove(0);
                    }
                }
            } else {
                self.trail.clear()
            }
            self.flight = (f.gliding() || f.tapping()).then_some(f);
        }
        if self.still() {
            self.idle_time = 0.;
            self.avatar.step(self.motion(), 0.);
            return;
        }
        let target = if self.recording() {
            self.control.level.clamp(0., 1.)
        } else {
            0.
        };
        if target != self.level_target {
            self.level_target = target;
            self.level_age = 0.;
            self.level_from = self.level
        }
        self.level_age += dt;
        self.level = if self.level_age >= 0.085 {
            target
        } else {
            self.level_from + (target - self.level_from) * self.level_age / 0.085
        };
        let tip = self.tip();
        if let Some(g) = &mut self.grip {
            g.age += dt;
            if dt > 0. && !self.reduced_motion {
                let h = dt.clamp(0.001, 0.05);
                for (i, x) in tip.into_iter().enumerate() {
                    let speed = ((x - g.last[i]) / h / 1200.).clamp(-1., 1.);
                    g.lean[i] += (speed - g.lean[i]) * (1. - (-h / 0.09).exp())
                }
                g.last = tip;
            }
        }
        if self.idle() && was_idle {
            self.idle_time += dt;
            if self.idle_time >= 9. && self.fidgets {
                self.idle_time %= 9.;
                self.avatar.restart()
            }
        } else {
            self.idle_time = 0.
        }
        if self.needs_redraw() || self.reduced_motion || dt == 0. {
            self.avatar.step(self.motion(), dt)
        }
    }
    pub fn pill(&self, label_width: f32) -> HitRect {
        let [x, y] = self.tip();
        let width = (label_width
            + if self.busy() { 72. } else { 32. }
            + if self.recording() { 37. } else { 0. })
        .min(self.width - 12.)
        .max(1.);
        HitRect {
            x: (x - width / 2.)
                .min(self.width - width - 6.)
                .max(6.)
                .round(),
            y: (if y >= 90. {
                y - 78.
            } else {
                y + SIZE * (1. - TIP[1]) + 6.
            })
            .min(self.height - 54.)
            .max(8.)
            .round(),
            width,
            height: 46.,
        }
    }
    pub fn input_regions(&self, pill: HitRect) -> InputRegions {
        let [x, y] = self.tip();
        InputRegions {
            stop: (self.shown() && self.busy()).then_some(HitRegion(HitRect {
                x: pill.x + pill.width - 41.,
                y: pill.y + 5.,
                width: 36.,
                height: 36.,
            })),
            grip: self.grip_ready().then_some(HitRegion(HitRect {
                x: x + SIZE * (0.24 - TIP[0]),
                y: y + SIZE * (0.20 - TIP[1]),
                width: SIZE * 0.54,
                height: SIZE * 0.62,
            })),
            close: self.menu_open().then_some(HitPill(pill)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hud() -> HudState {
        let mut h = HudState::new(1000, 1000);
        h.reduced_motion = false;
        h.gnome = false;
        h.update(ControlState::idle(0));
        h
    }
    fn event(seq: u64, phase: &str, action: &str) -> ControlState {
        ControlState {
            phase: phase.into(),
            active: true,
            action: action.into(),
            ..ControlState::idle(seq)
        }
    }
    #[test]
    fn heard_arrives_before_actions_and_expires_without_animation() {
        let mut h = hud();
        h.reduced_motion = true;
        h.show_heard = true;
        h.update(ControlState {
            heard: "open downloads".into(),
            active: false,
            ..event(1, "thinking", "")
        });
        assert_eq!(h.heard(), Some("open downloads"));
        assert!(!h.controlling() && h.control.points.is_empty());
        assert!(h.input_regions(h.pill(70.)).stop.is_some());
        assert_eq!(h.frame_requested(), Some((1, 1)));
        assert_eq!(h.freeze_requested, None);
        assert!(!h.needs_redraw());
        assert_eq!(h.next_wakeup(), Some(6.));
        h.tick(2.);
        h.update(ControlState {
            heard: "open downloads".into(),
            ..event(2, "acting", "Type")
        });
        assert_eq!(h.next_wakeup(), Some(4.));
        h.tick(4.);
        assert_eq!(h.heard(), None);
        assert_eq!(h.next_wakeup(), None);
        h.update(ControlState {
            heard: "open downloads".into(),
            ..event(3, "thinking", "")
        });
        assert_eq!(
            h.heard(),
            None,
            "Repeated control events must not restart the timer"
        );
    }

    #[test]
    fn new_recording_replaces_heard_and_typed_goals_never_show_it() {
        let mut h = hud();
        h.show_heard = true;
        h.update(ControlState {
            heard: "first command".into(),
            ..event(1, "thinking", "")
        });
        assert!(h.heard().is_some());
        h.update(event(2, "listening", ""));
        assert_eq!(h.heard(), None);
        h.update(ControlState {
            heard: "second command".into(),
            ..event(3, "thinking", "")
        });
        assert_eq!(h.heard(), Some("second command"));
        h.set_listening(true);
        assert_eq!(h.heard(), None);
        h.set_listening(false);
        h.update(ControlState {
            heard: "third command".into(),
            ..event(4, "thinking", "")
        });
        h.update(event(5, "thinking", ""));
        assert_eq!(
            h.heard(),
            None,
            "A typed goal must clear the previous voice command"
        );
        assert_eq!(h.frame_requested(), None);
        h.update(event(6, "acting", "Click"));
        assert_eq!(h.heard(), None);
        h.update(ControlState {
            heard: "third command".into(),
            ..event(7, "thinking", "")
        });
        h.disconnect();
        assert_eq!(h.heard(), None);
    }

    #[test]
    fn heard_is_opt_in_and_freezes_pause_its_reading_allowance() {
        let mut h = hud();
        h.reduced_motion = true;
        let spoken = ControlState {
            heard: "a".repeat(120),
            ..event(1, "thinking", "")
        };
        h.update(spoken.clone());
        assert_eq!(h.heard(), None);
        assert_eq!(h.next_wakeup(), None);
        h.show_heard = true;
        h.update(event(2, "listening", ""));
        h.update(ControlState { seq: 3, ..spoken });
        let reading = h.next_wakeup().unwrap();
        assert!((reading - 13.8).abs() < 0.001);
        h.tick(1.);
        h.update(ControlState {
            seq: 4,
            freeze_epoch: 4,
            ..h.control.clone()
        });
        assert_eq!(h.heard(), None);
        assert_eq!(h.next_wakeup(), None);
        h.tick(40.);
        h.update(ControlState {
            seq: 5,
            freeze_epoch: 0,
            ..h.control.clone()
        });
        assert!(h.heard().is_some());
        assert!((h.next_wakeup().unwrap() - (reading - 1.)).abs() < 0.001);
        h.tick(reading);
        assert_eq!(h.heard(), None);
    }

    #[test]
    fn heard_layout_avoids_widgets_and_the_entire_drag_path() {
        for [width, height] in [[1366, 768], [800, 600]] {
            let mut h = HudState::new(width, height);
            h.update(ControlState::idle(1));
            let (w, hgt) = (width as f32, height as f32);
            for [x, y] in [
                [8., 8.],
                [w / 2., 8.],
                [w - 8., 8.],
                [8., hgt / 2.],
                [w - 8., hgt / 2.],
                [8., hgt - 8.],
                [w / 2., hgt - 8.],
                [w - 8., hgt - 8.],
            ] {
                // A drag changes home; the layout must use the new pill, not the old anchor.
                h.settle([500., 500.]);
                assert!(h.begin_drag(w / 2., hgt / 2.));
                h.drag_to(x, y);
                h.end_drag();
                let pill = h.pill(110.);
                let reply = HitRect {
                    x: (w - 300.) / 2.,
                    y: (hgt - 120.) / 2.,
                    width: 300.,
                    height: 120.,
                };
                let bubble = h.heard_rect(pill, 260., 116., Some(reply)).unwrap();
                assert!(bubble.x >= 0. && bubble.y >= 0.);
                assert!(bubble.x + bubble.width <= w && bubble.y + bubble.height <= hgt);
                assert!(!bubble.overlaps(pill) && !bubble.overlaps(reply));
                h.control.points = vec![
                    [
                        (bubble.x * 1000. / w) as u32,
                        (bubble.y * 1000. / hgt) as u32,
                    ],
                    [
                        ((bubble.x + bubble.width) * 1000. / w) as u32,
                        ((bubble.y + bubble.height) * 1000. / hgt) as u32,
                    ],
                ];
                if let Some(moved) = h.heard_rect(pill, 260., 116., Some(reply)) {
                    assert!(!moved.overlaps(bubble), "Must leave the drag path clear");
                }
                h.control.points.clear();
            }
            let screen = HitRect {
                x: 0.,
                y: 0.,
                width: w,
                height: hgt,
            };
            assert!(h.heard_rect(screen, 260., 116., None).is_none());
        }
    }

    #[test]
    fn idle_timer_and_reduced_motion() {
        let mut h = hud();
        assert!(h.needs_redraw());
        h.tick(2.41);
        assert!(!h.needs_redraw());
        let u = h.avatar.uniforms(104);
        h.tick(1.);
        assert_eq!(u, h.avatar.uniforms(104));
        h.tick(h.next_wakeup().unwrap());
        assert!(h.needs_redraw());
        h.reduced_motion = true;
        h.tick(0.);
        assert!(!h.needs_redraw());
        assert_eq!(h.next_wakeup(), None);
        h.disconnect();
        assert!(!h.shown());
        h.set_listening(true);
        assert!(h.shown() && h.recording());
    }
    #[test]
    fn close_pill_input_matches_rounded_shape() {
        let pill = HitPill(HitRect {
            x: 10.,
            y: 20.,
            width: 140.,
            height: 46.,
        });
        let rows: Vec<_> = pill.rows().collect();
        for y in 19..67 {
            for x in 9..151 {
                let covered = rows
                    .iter()
                    .any(|&(left, top, width, _)| y == top && x >= left && x < left + width);
                assert_eq!(covered, pill.contains(x as f32 + 0.5, y as f32 + 0.5));
            }
        }
        assert!(pill.contains(12., 43.));
        assert!(!pill.contains(10., 20.));
    }

    #[test]
    fn close_menu_times_out_and_yields_to_work() {
        let mut h = hud();
        h.tick(8.);
        h.toggle_menu();
        assert!(h.pill_visible() && h.input_regions(h.pill(90.)).close.is_some());
        assert_eq!(h.next_wakeup(), Some(5.));
        h.tick(5.);
        assert!(!h.menu_open() && !h.pill_visible());
        h.toggle_menu();
        h.toggle_menu();
        assert!(!h.menu_open());
        for start in ["thinking", "listening", "acting", "observing", "permission"] {
            h.toggle_menu();
            assert!(h.menu_open());
            h.update(ControlState {
                active: true,
                ..event(h.control.seq + 1, start, "")
            });
            assert!(!h.menu_open(), "{start}");
            h.toggle_menu();
            assert!(!h.menu_open(), "{start}");
            assert!(h.input_regions(h.pill(90.)).stop.is_some());
            h.update(ControlState::idle(h.control.seq + 1));
            h.tick(1.);
        }
        h.toggle_menu();
        let [x, y] = h.tip();
        assert!(h.begin_drag(x, y) && !h.menu_open());
        h.toggle_menu();
        assert!(!h.menu_open());
        h.end_drag();
        h.toggle_menu();
        h.disconnect();
        assert!(!h.menu_open());
    }
    #[test]
    fn software_idle_gesture_runs_once() {
        let mut h = hud();
        h.fidgets = false;
        assert!(h.needs_redraw());
        h.tick(2.41);
        assert!(!h.needs_redraw());
        assert_eq!(h.next_wakeup(), None);
        h.tick(30.);
        assert!(!h.needs_redraw());
        h.update(event(2, "thinking", ""));
        assert!(h.needs_redraw());
        h.update(ControlState::idle(3));
        h.tick(0.);
        assert!(h.needs_redraw());
    }
    #[test]
    fn freeze_preempts_flight_and_waits_for_next_event() {
        let mut h = hud();
        h.update(ControlState {
            points: vec![[300, 500]],
            ..event(1, "acting", "Click")
        });
        h.tick(0.05);
        assert!(h.gliding());
        h.update(ControlState {
            freeze_epoch: 12,
            ..event(2, "observing", "")
        });
        assert_eq!(h.freeze_requested, Some((12, 2)));
        assert_eq!(h.frame_requested(), Some((12, 2)));
        assert_eq!(h.tip(), [300., 500.]);
        assert!(!h.needs_redraw());
        assert!(h.still());
        let frozen = h.avatar.uniforms(104);
        assert_eq!(frozen.motion[2], 1.);
        h.tick(100.);
        assert_eq!(frozen, h.avatar.uniforms(104));
        h.update(event(3, "acting", "Type text"));
        assert!(h.still());
        assert_eq!(h.freeze_requested, None);
        h.update(event(4, "observing", ""));
        assert!(h.still());
        h.update(event(5, "acting", "Launch editor"));
        assert!(!h.still());
        assert_eq!(h.pose(), Pose::Launch);
    }
    #[test]
    fn selective_hit_regions() {
        let mut h = hud();
        let input = h.input_regions(h.pill(32.));
        assert!(input.stop.is_none());
        let grip = input.grip.unwrap();
        assert!(!grip.contains(grip.0.x, grip.0.y));
        h.update(event(1, "permission", "Allow access?"));
        assert_eq!(h.activity(), "Allow access?");
        let input = h.input_regions(h.pill(100.));
        assert!(input.grip.is_none());
        assert!(!h.begin_drag(100., 100.));
        let stop = input.stop.unwrap();
        let r = stop.0;
        assert!(stop.contains(r.x + 18., r.y + 18.));
        assert!(!stop.contains(r.x, r.y));
        let rows: Vec<_> = stop.rows().collect();
        assert_eq!(rows.len(), 36);
        for y in r.y as i32..r.y as i32 + 36 {
            for x in r.x as i32..r.x as i32 + 36 {
                assert_eq!(
                    stop.contains(x as f32 + 0.5, y as f32 + 0.5),
                    rows.iter()
                        .any(|&(left, row, w, _)| y == row && x >= left && x < left + w)
                );
            }
        }
    }
    #[test]
    fn pickup_lean_clamp_and_drop() {
        let mut h = hud();
        h.gnome = true;
        assert!(h.begin_drag(950., 930.));
        assert_eq!(h.pose(), Pose::Grabbed);
        h.drag_to(-55., -55.);
        assert_eq!(h.tip(), [8., 38.]);
        h.tick(0.016);
        assert!(h.motion().drag_x < 0. && h.motion().drag_y < 0.);
        h.tick(0.26);
        assert_eq!(h.pose(), Pose::Dragged);
        h.drag_to(2000., 2000.);
        assert_eq!(h.end_drag(), Some([930., 930.]));
        assert_eq!(h.pose(), Pose::Dropped);
        h.tick(1.);
        assert_eq!(h.pose(), Pose::Idle);
        h.begin_drag(950., 960.);
        h.set_listening(true);
        assert!(!h.held());
    }
    #[test]
    fn persisted_thousandths() {
        let file = env::temp_dir().join(format!("wisp-home-{}", std::process::id()));
        save_position(&file, [850.25, 123.4]).unwrap();
        assert_eq!(load_position(&file).unwrap(), [850.3, 123.4]);
        for bad in ["NaN 7", "1200 800", "10", "no"] {
            fs::write(&file, bad).unwrap();
            assert!(load_position(&file).is_err())
        }
        fs::remove_file(file).unwrap()
    }
    #[test]
    fn drag_flight_snapshot_and_trail() {
        let mut h = hud();
        h.settle([100., 500.]);
        h.update(ControlState {
            points: vec![[900, 500], [900, 900]],
            ..event(1, "acting", "Drag")
        });
        assert_eq!(h.heading(), Direction::E);
        h.tick(0.09);
        assert_eq!(h.tip(), [800., 479.]);
        h.tick(0.09);
        assert_eq!(h.heading(), Direction::S);
        assert!(h.ripple().is_some());
        assert!(h.arrow().is_some());
        h.update(event(2, "observing", ""));
        assert!(!h.still());
        h.tick(0.065);
        assert_eq!(h.trail.len(), 14);
        assert_eq!(h.tip(), [900., 500.]);
        h.tick(0.16);
        assert_eq!(h.pose(), Pose::Drag);
        assert!((h.tip()[1] - 700.).abs() < 0.01);
        h.tick(0.18);
        assert!(h.still());
        assert_eq!(h.tip(), [900., 900.]);
        assert!(h.trail.is_empty());
    }
    #[test]
    fn double_beat_and_level() {
        let mut h = hud();
        h.update(ControlState {
            points: vec![[100, 100]],
            ..event(1, "acting", "Double-click")
        });
        assert_eq!(h.activity(), "Double-clicking");
        h.tick(0.225);
        assert!(h.motion().strike > 0.99);
        h.tick(0.14);
        assert!(h.motion().strike > 0.99);
        h.tick(0.1);
        assert_eq!(h.motion().strike, 0.);
        h.update(ControlState {
            level: 1.,
            ..event(2, "listening", "")
        });
        h.tick(0.0425);
        assert_eq!(h.level, 0.5);
        h.tick(0.0425);
        assert_eq!(h.level, 1.);
    }
}

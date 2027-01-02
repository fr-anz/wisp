//! Event-driven overlay. Coordinates and input regions are in logical pixels.
//! Call tick with elapsed seconds, including time slept between idle deadlines.
use crate::avatar::{Avatar, Direction, Motion, Pose, SIZE, Side};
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

    fn contains(self, [x, y]: Point) -> bool {
        (self.x..=self.x + self.width).contains(&x) && (self.y..=self.y + self.height).contains(&y)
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
fn bezier<const N: usize>(p: [[f32; N]; 4], t: f32) -> [f32; N] {
    let a = 1. - t;
    std::array::from_fn(|i| {
        a.powi(3) * p[0][i]
            + 3. * a * a * t * p[1][i]
            + 3. * a * t * t * p[2][i]
            + t.powi(3) * p[3][i]
    })
}
fn tangent<const N: usize>(p: [[f32; N]; 4], t: f32) -> [f32; N] {
    let a = 1. - t;
    std::array::from_fn(|i| {
        3. * a * a * (p[1][i] - p[0][i])
            + 6. * a * t * (p[2][i] - p[1][i])
            + 3. * t * t * (p[3][i] - p[2][i])
    })
}
#[derive(Clone, Copy)]
struct Flight {
    /// Normalized fingertip path; all channels share the same cubic weights.
    path: [Point; 4],
    tips: [Point; 4],
    bounds: [[f32; 4]; 4],
    target: Point,
    end: Option<Point>,
    duration: f32,
    /// Jump between places instead of sliding.
    instant: bool,
    /// Clock slope at departure. Shortening P1 while increasing this preserves velocity
    /// when a retarget close to an edge needs a tighter control polygon. Zero from rest.
    rate: f32,
    press: bool,
    twice: bool,
    right: bool,
    elapsed: f32,
}
impl Flight {
    fn timing(self) -> (f32, f32) {
        if self.duration == 0. || self.elapsed >= self.duration {
            return (1., 0.);
        }
        let t = (self.elapsed / self.duration).max(0.);
        let a = 1. - t;
        if self.rate == 0. {
            // From rest: slow start, fast middle, soft landing.
            return (t * t * (3. - 2. * t), 6. * t * a / self.duration);
        }
        let decay = ((2. - self.rate) * t).exp();
        (
            (1. - a * a * decay).clamp(0., 1.),
            a * decay * (2. + (self.rate - 2.) * a) / self.duration,
        )
    }
    fn gliding(self) -> bool {
        self.elapsed < self.duration + if self.end.is_some() { 0.130 } else { 0. }
    }
    fn tapping(self) -> bool {
        self.press && (0. ..0.400).contains(&(self.elapsed - self.duration))
    }
    fn drag(self) -> f32 {
        if self.instant {
            return f32::from(self.elapsed - self.duration >= 0.030);
        }
        ((self.elapsed - self.duration - 0.030) / 0.100).clamp(0., 1.)
    }
    fn strike(self) -> f32 {
        if !self.tapping() {
            return 0.;
        }
        let age = self.elapsed - self.duration;
        let (t, rise, fall) = if self.twice {
            (age % 0.065, 0.020, 0.045)
        } else {
            (age, 0.070, 0.210)
        };
        if self.twice && age >= 0.130 {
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
    overrides_mascot: bool,
}
pub struct HudState {
    pub avatar: Avatar,
    pub control: ControlState,
    pub connected: bool,
    pub listening: bool,
    pub gnome: bool,
    pub reduced_motion: bool,
    /// Fly between places. Off jumps straight there; other gestures keep playing.
    animate: bool,
    /// Flight speed, where 1 is normal.
    speed: f32,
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
    side: Side,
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
        let width = width.max(1) as f32;
        let height = height.max(1) as f32;
        let tip = Side::BottomRight.tip();
        let bounds = Side::BottomRight.bounds();
        let rest = if width > 1. && height > 1. {
            [
                (width * 0.920).min((width - SIZE * (bounds[2] - tip[0])).max(0.)) * 1000. / width,
                (height * 0.905).min((height - SIZE * (bounds[3] - tip[1])).max(0.)) * 1000.
                    / height,
            ]
        } else {
            // Wayland has not configured an output yet; retain normalized saved homes.
            [920., 905.]
        };
        Self {
            avatar: Avatar::default(),
            control: ControlState::idle(0),
            connected: false,
            listening: false,
            gnome: env::var("XDG_CURRENT_DESKTOP").is_ok_and(|v| v.contains("GNOME")),
            reduced_motion: env::var("WISP_REDUCED_MOTION").as_deref() == Ok("1"),
            animate: true,
            speed: 1.,
            fidgets: true,
            stop_hover: false,
            show_heard: false,
            heard: String::new(),
            heard_left: 0.,
            freeze_requested: None,
            width,
            height,
            rest,
            position: rest,
            side: Side::BottomRight,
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
    /// Applies from the next flight. Invalid settings fall back to the defaults.
    pub fn reload_motion(&mut self, config_dir: &Path) -> anyhow::Result<()> {
        use crate::app_backend::{Toggle, read_mascot_speed, read_toggle};
        let animate = read_toggle(config_dir, Toggle::AnimateMascot);
        let speed = read_mascot_speed(config_dir);
        self.animate = *animate.as_ref().unwrap_or(&true);
        self.speed = *speed.as_ref().unwrap_or(&100) as f32 / 100.;
        animate.and(speed).map(|_| ())
    }
    fn jumps(&self) -> bool {
        self.reduced_motion || !self.animate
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
    /// Captures pause; transcript and pointer-arrival barriers need an ordered commit.
    pub fn frame_requested(&self) -> Option<(u64, u64)> {
        self.freeze_requested.or_else(|| {
            let arrived = self.control.phase == "acting"
                && !self.control.points.is_empty()
                && self.flight.is_none_or(|f| f.elapsed >= f.duration);
            let heard = !self.control.active
                && self.control.phase == "thinking"
                && !self.control.heard.is_empty()
                && (!self.show_heard || self.heard().is_some());
            (arrived || heard).then_some((self.control.seq, self.control.seq))
        })
    }
    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width.max(1) as f32;
        self.height = height.max(1) as f32;
        if self.flight.is_none() && self.position == self.rest {
            self.settle(self.rest);
        }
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
                "Move" | "Mascot" => "Moving",
                "Drag" => "Dragging",
                "Scroll" => "Scrolling",
                "Type" | "Key" => "Typing",
                "Launch" => "Opening",
                "Focus" => "Focusing",
                "Place" => "Moving window",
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
    fn travel(&self, f: Flight) -> f32 {
        f.timing().0
    }
    fn location(&self, f: Flight) -> Point {
        let point = bezier(f.path, self.travel(f));
        let end = f.end.unwrap_or(f.target);
        self.pixels(std::array::from_fn(|i| {
            point[i] + (end[i] - f.target[i]) * f.drag()
        }))
    }
    fn velocity(&self, f: Flight) -> Point {
        let (t, speed) = f.timing();
        let mut velocity = tangent(f.path, t).map(|v| v * speed);
        if let Some(end) = f.end
            && !f.instant
            && (0.030..0.130).contains(&(f.elapsed - f.duration))
        {
            for (i, value) in velocity.iter_mut().enumerate() {
                *value += (end[i] - f.target[i]) / 0.100;
            }
        }
        velocity
    }
    pub fn tip(&self) -> Point {
        self.flight
            .map_or_else(|| self.pixels(self.position), |f| self.location(f))
    }
    #[cfg(test)]
    pub(crate) fn side(&self) -> Side {
        self.side
    }
    fn tip_uv(&self) -> Point {
        let Some(f) = self.flight else {
            return self.side.tip();
        };
        bezier(f.tips, self.travel(f))
    }
    /// Bounding rectangle in logical pixels where the mascot sprite is drawn.
    pub fn sprite(&self) -> HitRect {
        let [x, y] = self.tip();
        let [u, v] = self.tip_uv();
        HitRect {
            x: x - SIZE * u,
            y: y - SIZE * v,
            width: SIZE,
            height: SIZE,
        }
    }
    pub fn arrow(&self) -> Option<[Point; 2]> {
        let f = self.flight?;
        (f.gliding() && f.elapsed >= f.duration)
            .then_some([self.pixels(f.target), self.pixels(f.end?)])
    }
    pub fn ripple(&self) -> Option<(Point, f32, f32)> {
        let f = self.flight.filter(|f| f.tapping())?;
        let opacity = 1. - (f.elapsed - f.duration) / 0.4;
        Some((self.pixels(f.target), 1. - 0.85 * opacity.powi(3), opacity))
    }
    fn heading(&self) -> Direction {
        use Direction::*;
        let Some(f) = self.flight.filter(|f| f.gliding()) else {
            return Rest;
        };
        // Face the actual tangent when redirected, then bank into the pointing pose.
        if f.elapsed < f.duration && f.elapsed >= f.duration * 0.75 {
            return Rest;
        }
        let velocity = self.velocity(f);
        let direction = if velocity == [0.; 2] && f.elapsed < f.duration {
            [f.target[0] - f.path[0][0], f.target[1] - f.path[0][1]]
        } else {
            velocity
        };
        let [x, y] = self.pixels(direction);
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
                return if f.end.is_some() && f.elapsed >= f.duration {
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
            "Mascot" => Hold,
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
            side: self.side,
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
    fn side_overflow(&self, side: Side, target_px: Point) -> f32 {
        let [u0, v0, u1, v1] = side.bounds();
        let tip_uv = side.tip();
        let bx = target_px[0] - SIZE * tip_uv[0];
        let by = target_px[1] - SIZE * tip_uv[1];
        let body_left = bx + SIZE * u0;
        let body_top = by + SIZE * v0;
        let body_right = bx + SIZE * u1;
        let body_bottom = by + SIZE * v1;
        let body_overflow = (-body_left).max(0.)
            + (body_right - self.width).max(0.)
            + (-body_top).max(0.)
            + (body_bottom - self.height).max(0.);
        let pill = self.pill_for(target_px, tip_uv, 160.);
        let pill_overflow = (6. - pill.x).max(0.)
            + (pill.x + pill.width - (self.width - 6.)).max(0.)
            + (8. - pill.y).max(0.)
            + (pill.y + pill.height - (self.height - 8.)).max(0.);
        let covers_target = pill.padded(4.).contains(target_px);
        let overlaps_body = pill.x < body_right
            && pill.x + pill.width > body_left
            && pill.y < body_bottom
            && pill.y + pill.height > body_top;
        body_overflow
            + pill_overflow
            + if covers_target { 1000. } else { 0. }
            + if overlaps_body { 1000. } else { 0. }
    }
    fn choose_side(&self, target: Point, end: Option<Point>) -> Side {
        let target_px = self.pixels(target);
        let end_px = end.map(|p| self.pixels(p));
        let overflow = |side: Side| {
            self.side_overflow(side, target_px) + end_px.map_or(0., |p| self.side_overflow(side, p))
        };
        // Prefer clearance at both ends of a drag without sacrificing screen fit.
        let crosses_endpoint = |side: Side| {
            end_px.is_some_and(|end| {
                let pill = |at| self.pill_for(at, side.tip(), 160.).padded(4.);
                pill(target_px).contains(end) || pill(end).contains(target_px)
            })
        };
        let fits = |side| overflow(side) == 0. && !crosses_endpoint(side);
        if self.position != self.rest && fits(self.side) {
            return self.side;
        }
        const ORDER: [Side; 4] = [
            Side::BottomRight,
            Side::BottomLeft,
            Side::TopRight,
            Side::TopLeft,
        ];
        if let Some(&side) = ORDER.iter().find(|&&s| fits(s)) {
            return side;
        }
        ORDER
            .into_iter()
            .min_by(|&a, &b| {
                overflow(a)
                    .total_cmp(&overflow(b))
                    .then_with(|| crosses_endpoint(a).cmp(&crosses_endpoint(b)))
            })
            .unwrap_or(Side::BottomRight)
    }
    fn fly(&mut self, target: Point, end: Option<Point>, press: bool, to_side: Side) {
        let start = self.normalized(self.tip());
        let from_tip = self.tip_uv();
        let to_tip = to_side.tip();
        let (velocity, tip_velocity, from_bounds, bounds_velocity) =
            self.flight
                .map_or(([0.; 2], [0.; 2], self.side.bounds(), [0.; 4]), |f| {
                    let (t, speed) = f.timing();
                    (
                        self.velocity(f),
                        tangent(f.tips, t).map(|v| v * speed),
                        bezier(f.bounds, t),
                        tangent(f.bounds, t).map(|v| v * speed),
                    )
                });
        let distance = self.pixels([target[0] - start[0], target[1] - start[1]]);
        let duration = if self.jumps()
            || distance[0].hypot(distance[1]) < 0.5
                && self.pixels(velocity)[0].hypot(self.pixels(velocity)[1]) < 1.
                && from_tip == to_tip
        {
            0.
        } else {
            // At normal speed, 160 ms minimum, saturating by 80% of the screen diagonal.
            let longest = wisp_protocol::MASCOT_FLIGHT_MS as f32 / 1000.;
            let share = (distance[0].hypot(distance[1]) / (0.8 * self.width.hypot(self.height)))
                .min(1.)
                .sqrt();
            (0.160 + (longest - 0.160) * share) / self.speed
        };
        let to_bounds = to_side.bounds();
        let top_allow = if target == self.rest { 0. } else { 6.5 };
        let start_px = self.pixels(start);
        let velocity_px = self.pixels(velocity);
        // Each body edge is affine in fingertip, tip offset and silhouette bound.
        // Limit the shared tangent handle, never an individual velocity component.
        let mut handle = duration / 3.;
        for i in 0..4 {
            let axis = i % 2;
            let sign = if i < 2 { -1. } else { 1. };
            let edge = start_px[axis] + SIZE * (from_bounds[i] - from_tip[axis]);
            let speed = velocity_px[axis] + SIZE * (bounds_velocity[i] - tip_velocity[axis]);
            let limit = if i < 2 {
                if axis == 1 { -top_allow } else { 0. }
            } else if axis == 0 {
                self.width
            } else {
                self.height
            };
            if sign * speed > 0. {
                handle = handle.min(((limit - edge) / speed).max(0.));
            }
        }
        for axis in 0..2 {
            let speed = velocity_px[axis];
            if speed != 0. {
                let limit = if speed < 0. {
                    0.
                } else if axis == 0 {
                    self.width
                } else {
                    self.height
                };
                handle = handle.min(((limit - start_px[axis]) / speed).max(0.));
            }
        }
        // A positive handle keeps both the position and the velocity continuous.
        let resting = velocity == [0.; 2] && tip_velocity == [0.; 2] && bounds_velocity == [0.; 4];
        let rate = if duration == 0. || resting {
            0.
        } else {
            duration / (3. * handle.max(0.000_001))
        };
        let control1 = std::array::from_fn(|i| start[i] + velocity[i] * handle);
        let tip1 = std::array::from_fn(|i| from_tip[i] + tip_velocity[i] * handle);
        let bounds1 = std::array::from_fn(|i| from_bounds[i] + bounds_velocity[i] * handle);
        self.side = to_side;
        self.flight = Some(Flight {
            path: [start, control1, target, target],
            tips: [from_tip, tip1, to_tip, to_tip],
            bounds: [from_bounds, bounds1, to_bounds, to_bounds],
            target,
            end,
            duration,
            instant: self.jumps(),
            rate,
            press,
            twice: self.action() == "Double-click",
            right: self.action() == "Right-click",
            elapsed: 0.,
        });
        // Avoid constructing a stationary home flight, but retain arrival-relative gestures.
        if duration == 0. && !press && end.is_none() {
            self.flight = None;
        }
        self.position = end.unwrap_or(target);
        self.trail.clear();
        if !self.jumps() && duration > 0. {
            self.trail.push(self.tip())
        }
    }
    fn resting_point(&self, rest: Point) -> Point {
        let tip = Side::BottomRight.tip();
        let bounds = Side::BottomRight.bounds();
        let mut rest = self.pixels(rest);
        if self.width > 1. && self.height > 1. {
            for (i, value) in rest.iter_mut().enumerate() {
                let edge = if i == 0 { self.width } else { self.height };
                let min = (SIZE * (tip[i] - bounds[i])).max(0.);
                let max = (edge - SIZE * (bounds[i + 2] - tip[i])).max(0.);
                *value = value.clamp(min.min(max), max);
            }
        }
        self.normalized(rest)
    }
    pub fn settle(&mut self, rest: Point) {
        let rest = self.resting_point(rest);
        self.rest = rest;
        self.position = rest;
        self.side = Side::BottomRight;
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
            if self.position != self.rest {
                self.fly(self.rest, None, false, Side::BottomRight);
            }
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
        let mascot = self.control.active && self.action() == "Mascot";
        if mascot && let Some(grip) = &mut self.grip {
            grip.overrides_mascot = true;
        }
        if self.finished() {
            self.dismiss = 5.5;
        }
        if !self.drag_overrides_mascot() {
            if self.finished() {
                self.fly(self.rest, None, false, Side::BottomRight)
            } else if self.control.phase == "acting" && !self.control.points.is_empty() {
                let point = |p: [u32; 2]| p.map(|x| x as f32);
                let target = point(self.control.points[0]);
                if mascot {
                    self.rest = self.resting_point(target);
                    self.fly(self.rest, None, false, Side::BottomRight)
                } else {
                    let end = self.control.points.get(1).copied().map(point);
                    let side = self.choose_side(target, end);
                    self.fly(target, end, self.action() != "Move", side)
                }
            } else if matches!(self.control.phase.as_str(), "idle" | "listening")
                && self.position != self.rest
            {
                self.fly(self.rest, None, false, Side::BottomRight)
            }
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
            overrides_mascot: false,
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
    fn drag_overrides_mascot(&self) -> bool {
        self.grip.as_ref().is_some_and(|g| g.overrides_mascot) && !self.recording()
    }
    pub fn tick(&mut self, dt: f32) {
        let dt = dt.max(0.);
        // Captures omit the transcript entirely. Pause its reading allowance while hidden.
        if self.freeze_requested.is_none() {
            self.heard_left = (self.heard_left - dt).max(0.);
        }
        if self.freeze_requested.is_some() {
            // Pause the exact rendered pose and path, including a return home. A capture
            // must neither snap to the destination nor advance between compared frames.
            return;
        }
        if !self.grip_ready() && !self.drag_overrides_mascot() {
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
            if f.gliding() && !f.instant {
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
    fn pill_for(&self, [x, y]: Point, [u, v]: Point, label_width: f32) -> HitRect {
        self.pill_for_avoiding([x, y], [u, v], label_width, &[])
    }
    fn pill_for_avoiding(
        &self,
        [x, y]: Point,
        [u, v]: Point,
        label_width: f32,
        avoid: &[Point],
    ) -> HitRect {
        let width = (label_width
            + if self.busy() { 72. } else { 32. }
            + if self.recording() { 37. } else { 0. })
        .min(self.width - 12.)
        .max(1.);
        let box_x = x - SIZE * u;
        let box_y = y - SIZE * v;
        let center_x = box_x + SIZE * 0.5;
        let above_y = box_y - 58.;
        let below_y = box_y + SIZE + 6.;
        let clamped_x = (center_x - width / 2.)
            .min(self.width - width - 6.)
            .max(6.)
            .round();
        let pill_y = if above_y >= 8. { above_y } else { below_y };
        let default = HitRect {
            x: clamped_x,
            y: pill_y.min(self.height - 54.).max(8.).round(),
            width,
            height: 46.,
        };
        if avoid.is_empty() || !avoid.iter().any(|&p| default.padded(4.).contains(p)) {
            return default;
        }
        let sprite = HitRect {
            x: box_x,
            y: box_y,
            width: SIZE,
            height: SIZE,
        };
        let side_y = (box_y + (SIZE - 46.) / 2.)
            .min(self.height - 54.)
            .max(8.)
            .round();
        let fits_screen = |r: HitRect| {
            r.x >= 6.
                && r.x + r.width <= self.width - 6.
                && r.y >= 8.
                && r.y + r.height <= self.height - 8.
        };
        let clears_points = |r: HitRect| !avoid.iter().any(|&p| r.padded(4.).contains(p));
        let (min_avoid_y, max_avoid_y) = avoid
            .iter()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &[_, py]| {
                (lo.min(py), hi.max(py))
            });
        let candidates = [
            HitRect {
                x: clamped_x,
                y: above_y.round(),
                width,
                height: 46.,
            },
            HitRect {
                x: clamped_x,
                y: below_y.round(),
                width,
                height: 46.,
            },
            HitRect {
                x: (box_x - width - 6.).round(),
                y: side_y,
                width,
                height: 46.,
            },
            HitRect {
                x: (box_x + SIZE + 6.).round(),
                y: side_y,
                width,
                height: 46.,
            },
            HitRect {
                x: clamped_x,
                y: (max_avoid_y + 5.).ceil(),
                width,
                height: 46.,
            },
            HitRect {
                x: clamped_x,
                y: (min_avoid_y - 51.).floor(),
                width,
                height: 46.,
            },
            HitRect {
                x: clamped_x,
                y: 8.,
                width,
                height: 46.,
            },
            HitRect {
                x: clamped_x,
                y: (self.height - 54.).floor(),
                width,
                height: 46.,
            },
        ];
        candidates
            .into_iter()
            .find(|&r| fits_screen(r) && !r.overlaps(sprite) && clears_points(r))
            .or_else(|| {
                candidates
                    .into_iter()
                    .find(|&r| fits_screen(r) && clears_points(r))
            })
            .unwrap_or(default)
    }
    pub fn pill(&self, label_width: f32) -> HitRect {
        let mut avoid = [[0.; 2]; 2];
        let count = if self.control.phase == "acting" && self.action() != "Mascot" {
            let n = self.control.points.len().min(avoid.len());
            for (slot, point) in avoid.iter_mut().zip(&self.control.points) {
                *slot = self.pixels(point.map(|v| v as f32));
            }
            n
        } else {
            0
        };
        self.pill_for_avoiding(self.tip(), self.tip_uv(), label_width, &avoid[..count])
    }
    pub fn input_regions(&self, pill: HitRect) -> InputRegions {
        let sprite = self.sprite();
        InputRegions {
            stop: (self.shown() && self.busy()).then_some(HitRegion(HitRect {
                x: pill.x + pill.width - 41.,
                y: pill.y + 5.,
                width: 36.,
                height: 36.,
            })),
            grip: self.grip_ready().then_some(HitRegion(HitRect {
                x: sprite.x + SIZE * 0.24,
                y: sprite.y + SIZE * 0.20,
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
    fn mascot_home_survives_task_pointer_targets_and_saved_position_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mascot-position");
        let mut h = hud();
        let initial = h.tip();
        h.update(ControlState {
            points: vec![[200, 700]],
            ..event(1, "acting", "Mascot")
        });
        assert_eq!(h.tip(), initial);
        assert_eq!(h.rest, [200., 700.]);
        assert!(h.gliding());
        assert_eq!(h.frame_requested(), None);
        h.tick(0.701);
        assert_eq!(h.tip(), [200., 700.]);
        assert_eq!(h.frame_requested(), Some((1, 1)));
        assert_eq!(h.side, Side::BottomRight);
        assert_eq!(h.heading(), Direction::Rest);
        assert_eq!(h.pose(), Pose::Hold);
        assert!(!h.motion().pointing);
        assert!(h.ripple().is_none() && h.arrow().is_none());
        save_position(&path, h.rest).unwrap();
        h.update(ControlState {
            phase: "done".into(),
            ..ControlState::idle(2)
        });
        h.tick(6.);
        assert_eq!(h.tip(), [200., 700.]);
        h.update(ControlState {
            points: vec![[900, 100]],
            ..event(3, "acting", "Click")
        });
        h.tick(1.);
        assert_eq!(h.tip(), [900., 100.]);
        h.update(ControlState::idle(4));
        h.tick(0.701);
        assert_eq!(h.tip(), [200., 700.]);
        let mut restarted = hud();
        restarted.settle(load_position(&path).unwrap());
        assert_eq!(restarted.rest, h.rest);
        assert_eq!(restarted.tip(), h.tip());
        assert!(restarted.begin_drag(200., 700.));
        restarted.drag_to(300., 400.);
        assert_eq!(restarted.end_drag(), Some([300., 400.]));
    }

    #[test]
    fn mascot_repeated_sequence_never_restarts_flight_or_reapplies_home() {
        let mut h = hud();
        let moving = ControlState {
            points: vec![[300, 400]],
            ..event(1, "acting", "Mascot")
        };
        h.update(moving.clone());
        h.tick(0.1);
        let elapsed = h.flight.unwrap().elapsed;
        let tip = h.tip();
        h.update(moving.clone());
        assert_eq!(h.flight.unwrap().elapsed, elapsed);
        assert_eq!(h.tip(), tip);
        h.tick(1.);
        h.update(moving);
        assert_eq!(h.rest, [300., 400.]);
        assert_eq!(h.tip(), [300., 400.]);
        assert!(h.flight.is_none());
    }

    #[test]
    fn active_drag_wins_over_mascot_then_the_next_drag_still_works() {
        let mut h = hud();
        h.settle([400., 500.]);
        assert!(h.begin_drag(400., 500.));
        h.drag_to(450., 550.);
        let moving = ControlState {
            points: vec![[0, 999]],
            ..event(1, "acting", "Mascot")
        };
        h.update(moving.clone());
        assert!(h.held());
        assert_eq!(h.rest, [450., 550.]);
        assert!(h.flight.is_none());
        h.drag_to(550., 650.);
        h.update(moving.clone());
        assert!(h.held());
        assert_eq!(h.end_drag(), Some([550., 650.]));
        h.update(moving);
        assert_eq!(h.rest, [550., 650.]);
        assert!(h.flight.is_none());
        h.update(event(2, "thinking", ""));
        h.update(ControlState::idle(3));
        assert!(h.begin_drag(550., 650.));
        h.drag_to(600., 700.);
        assert_eq!(h.end_drag(), Some([600., 700.]));
    }

    #[test]
    fn mascot_corners_edges_and_reduced_motion_keep_body_bubble_and_stop_visible() {
        for [width, height] in [[800, 600], [1366, 768]] {
            for reduced_motion in [false, true] {
                for y in [0, 500, 999] {
                    for x in [0, 500, 999] {
                        let mut h = HudState::new(width, height);
                        h.reduced_motion = reduced_motion;
                        h.gnome = false;
                        h.update(ControlState::idle(0));
                        h.update(ControlState {
                            points: vec![[x, y]],
                            ..event(1, "acting", "Mascot")
                        });
                        if reduced_motion {
                            assert!(h.flight.is_none());
                            assert_eq!(h.tip(), h.pixels(h.rest));
                            assert_eq!(h.frame_requested(), Some((1, 1)));
                        } else if let Some(flight) = h.flight {
                            // A corner can already be his home, and then he does not fly.
                            assert_eq!(h.frame_requested(), None);
                            for frame in 0..=60 {
                                let flight = Flight {
                                    elapsed: flight.duration * frame as f32 / 60.,
                                    ..flight
                                };
                                let t = flight.timing().0;
                                let point = h.location(flight);
                                let tip = bezier(flight.tips, t);
                                let bounds = bezier(flight.bounds, t);
                                let edges: [f32; 4] = std::array::from_fn(|i| {
                                    point[i % 2] + SIZE * (bounds[i] - tip[i % 2])
                                });
                                assert!(edges[0] >= -0.001 && edges[1] >= -0.001);
                                assert!(edges[2] <= h.width + 0.001);
                                assert!(edges[3] <= h.height + 0.001);
                            }
                            h.tick(0.701);
                        }
                        let sprite = h.sprite();
                        let [left, top, right, bottom] = Side::BottomRight.bounds();
                        assert!(sprite.x + SIZE * left >= -0.001);
                        assert!(sprite.y + SIZE * top >= -0.001);
                        assert!(sprite.x + SIZE * right <= h.width + 0.001);
                        assert!(sprite.y + SIZE * bottom <= h.height + 0.001);
                        for label in [55., 115., 160.] {
                            let pill = h.pill(label);
                            let stop = h.input_regions(pill).stop.unwrap().0;
                            for rect in [pill, stop] {
                                assert!(rect.x >= 0. && rect.y >= 0.);
                                assert!(rect.x + rect.width <= h.width);
                                assert!(rect.y + rect.height <= h.height);
                            }
                        }
                        assert_eq!(h.side, Side::BottomRight);
                        assert_eq!(h.pose(), Pose::Hold);
                        assert!(!h.motion().pointing);
                        assert!(h.ripple().is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn flight_duration_scales_and_starts_and_stops_at_rest() {
        let mut h = hud();
        h.settle([100., 500.]);
        let mut previous = 0.;
        for x in [101., 120., 300., 600., 1000.] {
            h.flight = None;
            h.position = h.rest;
            h.fly([x, 500.], None, false, Side::BottomLeft);
            let f = h.flight.unwrap();
            assert!((0.160..=0.700).contains(&f.duration));
            assert!(f.duration >= previous);
            previous = f.duration;
            assert_eq!(h.velocity(f), [0.; 2]);
            let departing = Flight {
                elapsed: 0.00001,
                ..f
            };
            let arriving = Flight {
                elapsed: f.duration - 0.00001,
                ..f
            };
            assert!(
                h.pixels(h.velocity(departing))[0].hypot(h.pixels(h.velocity(departing))[1]) < 5.
            );
            assert!(
                h.pixels(h.velocity(arriving))[0].hypot(h.pixels(h.velocity(arriving))[1]) < 5.
            );
            let landed = Flight {
                elapsed: f.duration,
                ..f
            };
            assert_eq!(h.location(landed), h.pixels(f.target));
            assert_eq!(h.velocity(landed), [0.; 2]);
        }
        h.settle([0., 0.]);
        h.fly([1000., 1000.], None, false, Side::TopLeft);
        assert!((h.flight.unwrap().duration - 0.700).abs() < 0.001);
    }

    #[test]
    fn flight_is_straight_with_a_slow_start_fast_middle_and_soft_landing() {
        let mut h = hud();
        h.settle([100., 200.]);
        let start = h.tip();
        h.fly([900., 800.], None, false, Side::BottomRight);
        let f = h.flight.unwrap();
        let end = h.pixels(f.target);
        let covered = |part: f32| {
            let point = h.location(Flight {
                elapsed: f.duration * part,
                ..f
            });
            let [x, y] = std::array::from_fn(|i| (point[i] - start[i]) / (end[i] - start[i]));
            assert!((x - y).abs() < 0.001, "left the straight line: {x} {y}");
            x
        };
        assert!(covered(0.25) < 0.08);
        assert!((covered(0.5) - 0.5).abs() < 0.01);
        assert!(covered(0.75) > 0.92);
    }

    #[test]
    fn retarget_preserves_fingertip_sprite_and_velocity() {
        let mut h = hud();
        h.settle([100., 500.]);
        h.fly([900., 200.], None, false, Side::BottomLeft);
        h.tick(h.flight.unwrap().duration * 0.4);
        let point = h.tip();
        let sprite = h.sprite();
        let speed = h.pixels(h.velocity(h.flight.unwrap()));
        h.fly([200., 800.], None, false, Side::TopRight);
        for (a, b) in h.tip().into_iter().zip(point) {
            assert!((a - b).abs() < 0.001);
        }
        assert!((h.sprite().x - sprite.x).abs() < 0.001);
        assert!((h.sprite().y - sprite.y).abs() < 0.001);
        for (a, b) in h
            .pixels(h.velocity(h.flight.unwrap()))
            .into_iter()
            .zip(speed)
        {
            assert!((a - b).abs() < 0.1, "{a} != {b}");
        }
        h.tick(0.0001);
        let after = h.tip();
        assert!((after[0] - point[0]) * speed[0] > 0.);
        assert!((after[1] - point[1]) * speed[1] > 0.);
    }

    #[test]
    fn grid_of_flights_and_retargets_stays_on_screen_and_lands_exactly() {
        let grid = [0, 250, 500, 750, 1000];
        for [width, height] in [[800, 600], [1366, 768]] {
            let mut h = HudState::new(width, height);
            h.reduced_motion = false;
            h.update(ControlState::idle(0));
            for &y in &grid {
                for &x in &grid {
                    let target = [x as f32, y as f32];
                    for redirect in [false, true] {
                        h.settle([if x < 500 { 900. } else { 100. }, 500.]);
                        let side = h.choose_side(target, None);
                        h.fly(target, None, false, side);
                        if redirect {
                            h.tick(h.flight.unwrap().duration * 0.45);
                            let before = h.tip();
                            let velocity = h.pixels(h.velocity(h.flight.unwrap()));
                            let target = [1000. - target[0], 1000. - target[1]];
                            let side = h.choose_side(target, None);
                            h.fly(target, None, false, side);
                            for (a, b) in h.tip().into_iter().zip(before) {
                                assert!((a - b).abs() < 0.001);
                            }
                            for (a, b) in h
                                .pixels(h.velocity(h.flight.unwrap()))
                                .into_iter()
                                .zip(velocity)
                            {
                                assert!((a - b).abs() < 0.1);
                            }
                        }
                        let f = h.flight.unwrap();
                        for frame in 0..=60 {
                            let f = Flight {
                                elapsed: f.duration * frame as f32 / 60.,
                                ..f
                            };
                            let t = f.timing().0;
                            let point = h.location(f);
                            let tip = bezier(f.tips, t);
                            let bounds = bezier(f.bounds, t);
                            let edges: [f32; 4] = std::array::from_fn(|i| {
                                point[i % 2] + SIZE * (bounds[i] - tip[i % 2])
                            });
                            assert!(edges[0] >= -0.01 && edges[2] <= h.width + 0.01, "{edges:?}");
                            assert!(
                                edges[1] >= -6.51 && edges[3] <= h.height + 0.01,
                                "{edges:?}"
                            );
                            assert!(point[0] >= -0.01 && point[0] <= h.width + 0.01);
                            assert!(point[1] >= -0.01 && point[1] <= h.height + 0.01);
                        }
                        h.tick(f.duration + 0.001);
                        for (a, b) in h.tip().into_iter().zip(h.pixels(f.target)) {
                            assert!((a - b).abs() < 0.01);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn rendered_fingertip_lands_within_one_pixel_from_each_side() {
        let mut h = hud();
        for target in [[0, 0], [1000, 0], [0, 1000], [1000, 1000], [500, 500]] {
            let side = h.choose_side(target.map(|v| v as f32), None);
            h.update(ControlState {
                points: vec![target],
                ..event(h.control.seq + 1, "acting", "Click")
            });
            assert_eq!(h.side, side);
            let duration = h.flight.unwrap().duration;
            let frames = (duration / 0.008).ceil().max(1.) as u32;
            for _ in 0..frames {
                h.tick(duration / frames as f32);
            }
            // Roundoff may leave the final sample just before the exact endpoint.
            h.tick(0.00001);
            let sprite = h.sprite();
            let tip = h.avatar.uniforms(104).tip;
            let [x, y] = h.pixels(target.map(|v| v as f32));
            assert!((sprite.x + SIZE * tip[0] - x).hypot(sprite.y + SIZE * tip[1] - y) < 1.);
            h.tick(0.401);
        }
    }

    #[test]
    fn speed_scales_flights_and_animation_off_jumps_straight_there() {
        let dir = tempfile::tempdir().unwrap();
        let set = |name: &str, value: &str| std::fs::write(dir.path().join(name), value).unwrap();
        let click = |h: &mut HudState, seq| {
            h.update(ControlState {
                points: vec![[200, 300]],
                ..event(seq, "acting", "Click")
            });
        };
        let mut h = hud();
        h.reduced_motion = false;
        let home = h.tip();
        h.reload_motion(dir.path()).unwrap();
        click(&mut h, 1);
        let normal = h.flight.unwrap().duration;
        for (seq, percent) in [(2, 50), (3, 200)] {
            h.settle(h.rest);
            set("mascot-speed", &percent.to_string());
            h.reload_motion(dir.path()).unwrap();
            click(&mut h, seq);
            let duration = h.flight.unwrap().duration;
            assert!((duration - normal * 100. / percent as f32).abs() < 0.001);
            assert_eq!(h.tip(), home);
            h.tick(duration * 0.99);
            assert!(h.frame_requested().is_none());
            h.tick(duration * 0.02);
            assert_eq!(h.frame_requested(), Some((seq, seq)));
        }
        // Off: at the target, and ready to act, in the very first frame.
        h.settle(h.rest);
        set("animate-mascot", "off");
        h.reload_motion(dir.path()).unwrap();
        click(&mut h, 4);
        assert_eq!(h.tip(), h.pixels([200., 300.]));
        assert_eq!(h.frame_requested(), Some((4, 4)));
        assert!(h.trail.is_empty());
        // A drag goes from one end to the other without passing between.
        let (from, to) = ([200., 300.], [700., 600.]);
        h.update(ControlState {
            points: vec![[200, 300], [700, 600]],
            ..event(5, "acting", "Drag")
        });
        for _ in 0..20 {
            assert!([h.pixels(from), h.pixels(to)].contains(&h.tip()));
            assert!(h.trail.is_empty());
            h.tick(0.010);
        }
        assert_eq!(h.tip(), h.pixels(to));
        h.update(ControlState::idle(6));
        assert_eq!(h.tip(), home);
        // Back on: the chosen speed is still there.
        set("animate-mascot", "on");
        h.reload_motion(dir.path()).unwrap();
        click(&mut h, 7);
        assert!((h.flight.unwrap().duration - normal / 2.).abs() < 0.001);
        // Damaged files mean the defaults, not a frozen or runaway mascot.
        set("mascot-speed", "0");
        set("animate-mascot", "maybe");
        assert!(h.reload_motion(dir.path()).is_err());
        h.settle(h.rest);
        click(&mut h, 8);
        assert_eq!(h.flight.unwrap().duration, normal);
    }

    #[test]
    fn home_and_listening_fly_but_settle_is_immediate() {
        for listening in [false, true] {
            let mut h = hud();
            h.update(ControlState {
                points: vec![[200, 300]],
                ..event(1, "acting", "Move")
            });
            h.tick(1.);
            let point = h.tip();
            if listening {
                h.set_listening(true);
            } else {
                h.update(ControlState::idle(2));
            }
            assert_eq!(h.tip(), point);
            assert!(h.gliding());
            h.tick(0.701);
            assert_eq!(h.tip(), h.pixels(h.rest));
            h.settle([500., 500.]);
            assert_eq!(h.tip(), [500., 500.]);
            assert!(h.flight.is_none());
        }
    }

    fn visible_stop(h: &HudState, pill: HitRect) -> HitRegion {
        let stop = h
            .input_regions(pill)
            .stop
            .expect("Stop must remain clickable");
        let r = stop.0;
        assert!(r.x >= 0. && r.x + r.width <= h.width);
        assert!(r.y >= 0. && r.y + r.height <= h.height);
        stop
    }

    #[test]
    fn pointer_arrival_clears_the_previous_stop_center() {
        for reduced in [false, true] {
            for action in [
                "Click",
                "Double-click",
                "Right-click",
                "Middle-click",
                "Drag",
                "Scroll",
            ] {
                let mut h = HudState::new(1366, 768);
                h.gnome = false;
                h.reduced_motion = reduced;
                h.settle(h.normalized([363., 284.]));
                h.update(event(1, "thinking", ""));
                let stop = visible_stop(&h, h.pill(160.));
                assert_eq!([stop.0.x + 18., stop.0.y + 18.], [489., 229.]);
                // Protocol points are rounded to thousandths of the output.
                let target = h.normalized([489., 229.]).map(|v| v.round() as u32);
                let [tx, ty] = h.pixels(target.map(|v| v as f32));
                assert!(stop.contains(tx, ty));
                let mut points = vec![target];
                if action == "Drag" {
                    points.push([600, 500]);
                }
                h.update(ControlState {
                    points,
                    ..event(2, "acting", action)
                });
                if !reduced {
                    let half = h.flight.unwrap().duration / 2.;
                    h.tick(half);
                    assert_eq!(h.frame_requested(), None);
                    visible_stop(&h, h.pill(160.));
                    h.tick(half);
                }
                assert_eq!(h.frame_requested(), Some((2, 2)));
                let pill = h.pill(160.);
                let stop = visible_stop(&h, pill);
                for [x, y] in [[tx, ty], [489., 229.]] {
                    assert!(!stop.contains(x, y) && !pill.contains([x, y]), "{action}");
                }
                h.update(event(3, "observing", ""));
                visible_stop(&h, h.pill(160.));
            }
        }
    }

    #[test]
    fn drag_pill_clears_both_endpoints_and_stop_stays_on_screen() {
        for (start, end) in [
            ([500, 300], [500, 240]),
            ([500, 240], [500, 300]),
            ([500, 0], [700, 0]),
            ([500, 1000], [700, 1000]),
            ([0, 500], [0, 440]),
            ([1000, 500], [1000, 440]),
        ] {
            let mut h = hud();
            h.update(ControlState {
                points: vec![start, end],
                ..event(1, "acting", "Drag")
            });
            h.tick(h.flight.unwrap().duration);
            let start = start.map(|v| v as f32);
            let end = end.map(|v| v as f32);
            assert_eq!(h.tip(), start);
            for at in [start, end] {
                let pill = h.pill_for(at, h.side.tip(), 160.);
                let stop = visible_stop(&h, pill);
                assert!(pill.x >= 0. && pill.x + pill.width <= h.width);
                assert!(pill.y >= 0. && pill.y + pill.height <= h.height);
                for point in [start, end] {
                    assert!(!pill.padded(4.).contains(point), "{at:?} {point:?}");
                    assert!(!stop.contains(point[0], point[1]));
                }
                if start[0] == 500. && end[0] == 500. {
                    assert_eq!(h.side, Side::TopRight);
                    assert_eq!(h.side_overflow(h.side, at), 0.);
                    let [u, v] = h.side.tip();
                    let [left, top, right, bottom] = h.side.bounds();
                    let body = HitRect {
                        x: at[0] + (left - u) * SIZE,
                        y: at[1] + (top - v) * SIZE,
                        width: (right - left) * SIZE,
                        height: (bottom - top) * SIZE,
                    };
                    // The pointing fingertip touches the silhouette boundary.
                    for point in [start, end] {
                        assert!(!body.padded(-0.01).contains(point));
                    }
                }
            }
        }
    }

    #[test]
    fn edge_drag_keeps_stop_clear_of_both_endpoints_throughout_delayed_dispatch() {
        for (width, height, cases) in [
            (
                1000,
                1000,
                vec![
                    ([970, 100], [970, 155]),
                    ([30, 100], [30, 155]),
                    ([970, 900], [970, 845]),
                    ([970, 40], [970, 150]),
                    ([500, 300], [500, 240]),
                ],
            ),
            (
                240,
                1000,
                vec![([875, 150], [875, 40]), ([875, 850], [875, 960])],
            ),
        ] {
            for reduced in [false, true] {
                for &(start, end) in &cases {
                    let mut h = HudState::new(width, height);
                    h.reduced_motion = reduced;
                    h.gnome = false;
                    h.update(ControlState::idle(0));
                    h.update(ControlState {
                        points: vec![start, end],
                        ..event(1, "acting", "Drag")
                    });
                    if let Some(f) = h.flight {
                        h.tick(f.duration);
                    }
                    assert_eq!(h.frame_requested(), Some((1, 1)));
                    let start_px = h.pixels(start.map(|v| v as f32));
                    let end_px = h.pixels(end.map(|v| v as f32));
                    // Check arrival, every frame of the 130 ms drag animation, and post-drag
                    // (e.g. when scene recheck or pointer open finishes after the HUD animation).
                    for step in 0..=20 {
                        if step > 0 {
                            h.tick(0.010);
                        }
                        for label_w in [55., 115., 160.] {
                            let pill = h.pill(label_w);
                            let stop = visible_stop(&h, pill);
                            assert!(pill.x >= 0. && pill.x + pill.width <= h.width);
                            assert!(pill.y >= 0. && pill.y + pill.height <= h.height);
                            for point in [start_px, end_px] {
                                assert!(
                                    !pill.padded(4.).contains(point),
                                    "{width}x{height} reduced={reduced} step={step} {start:?}->{end:?} pill={pill:?} point={point:?}"
                                );
                                assert!(
                                    !stop.contains(point[0], point[1]),
                                    "{width}x{height} reduced={reduced} step={step} {start:?}->{end:?} stop={stop:?} point={point:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn arrival_ack_reduced_motion_and_landed_idle_do_not_redraw() {
        for reduced in [false, true] {
            let mut h = hud();
            h.reduced_motion = reduced;
            h.fidgets = false;
            h.update(ControlState {
                points: vec![[200, 300]],
                ..event(1, "acting", "Move")
            });
            if !reduced {
                assert_eq!(h.frame_requested(), None);
                h.tick(h.flight.unwrap().duration);
            }
            assert_eq!(h.tip(), [200., 300.]);
            assert_eq!(h.frame_requested(), Some((1, 1)));
            h.update(ControlState::idle(2));
            h.tick(3.);
            assert!(!h.needs_redraw());
            assert_eq!(h.next_wakeup(), None);
            let uniforms = h.avatar.uniforms(104);
            h.tick(60.);
            assert_eq!(uniforms, h.avatar.uniforms(104));
        }
    }

    #[test]
    fn freeze_midflight_and_home_keeps_identical_software_capture_frames() {
        for home in [false, true] {
            let mut h = HudState::new(320, 240);
            h.reduced_motion = false;
            h.update(ControlState {
                points: vec![[200, 300]],
                ..event(1, "acting", "Move")
            });
            if home {
                h.tick(0.701);
                h.update(ControlState::idle(2));
            }
            h.tick(0.050);
            let point = h.tip();
            let elapsed = h.flight.unwrap().elapsed;
            let pose = h.avatar.uniforms(104);
            h.update(ControlState {
                freeze_epoch: 4,
                ..event(4, "observing", "")
            });
            assert_eq!(h.tip(), point);
            assert_eq!(h.avatar.uniforms(104), pose);
            assert_eq!(h.frame_requested(), Some((4, 4)));
            let mut renderer = crate::renderer::HudCompositor::software();
            let before = renderer.render_to_argb8888(&h, 320, 240, 1.);
            h.tick(30.);
            assert_eq!(h.flight.unwrap().elapsed, elapsed);
            assert_eq!(h.tip(), point);
            assert_eq!(before, renderer.render_to_argb8888(&h, 320, 240, 1.));
            assert!(!h.needs_redraw());
            h.update(event(5, "thinking", ""));
            assert_eq!(h.tip(), point);
            h.tick(0.701);
            assert!(!h.gliding());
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
    fn freeze_pauses_flight_and_waits_for_next_event() {
        let mut h = hud();
        h.update(ControlState {
            points: vec![[300, 500]],
            ..event(1, "acting", "Click")
        });
        h.tick(0.05);
        assert!(h.gliding());
        let point = h.tip();
        let frozen = h.avatar.uniforms(104);
        h.update(ControlState {
            freeze_epoch: 12,
            ..event(2, "observing", "")
        });
        assert_eq!(h.freeze_requested, Some((12, 2)));
        assert_eq!(h.frame_requested(), Some((12, 2)));
        assert_eq!(h.tip(), point);
        assert!(!h.needs_redraw());
        assert!(h.still());
        h.tick(100.);
        assert_eq!(frozen, h.avatar.uniforms(104));
        h.update(event(3, "acting", "Type text"));
        assert_eq!(h.tip(), point);
        h.tick(1.);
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
        let arrival = h.flight.unwrap().duration;
        h.tick(arrival * 0.5);
        assert!(h.tip()[0] > 100. && h.tip()[0] < 900.);
        assert!(h.ripple().is_none());
        h.tick(arrival * 0.5);
        assert!(h.ripple().is_some());
        assert!(h.arrow().is_some());
        assert_eq!(h.frame_requested(), Some((1, 1)));
        h.update(event(2, "observing", ""));
        assert!(!h.still());
        h.tick(0.030);
        assert!((h.tip()[0] - 900.).hypot(h.tip()[1] - 500.) < 0.01);
        h.tick(0.050);
        assert_eq!(h.heading(), Direction::S);
        assert_eq!(h.pose(), Pose::Drag);
        assert!((h.tip()[1] - 700.).abs() < 0.01);
        h.tick(0.321);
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
        let arrival = h.flight.unwrap().duration;
        h.tick(arrival + 0.020);
        assert!(h.motion().strike > 0.99);
        h.tick(0.065);
        assert!(h.motion().strike > 0.99);
        h.tick(0.060);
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
    #[test]
    fn grid_of_targets_keeps_body_pill_and_stop_on_screen_and_off_target() {
        let grid = [0, 20, 80, 250, 500, 750, 920, 980, 1000];
        for (w, h_px) in [(1366, 768), (800, 600)] {
            for &v in &grid {
                for &u in &grid {
                    let mut h = HudState::new(w, h_px);
                    h.reduced_motion = false;
                    h.gnome = false;
                    h.update(ControlState::idle(0));
                    h.update(ControlState {
                        points: vec![[u, v]],
                        ..event(1, "acting", "Double-click")
                    });
                    for _ in 0..40 {
                        h.tick(0.016);
                    }
                    let [tx, ty] = h.tip();
                    let s = h.sprite();
                    assert_eq!((s.width, s.height), (SIZE, SIZE));
                    let [u0, v0, u1, v1] = h.side.bounds();
                    let body_left = s.x + SIZE * u0;
                    let body_top = s.y + SIZE * v0;
                    let body_right = s.x + SIZE * u1;
                    let body_bottom = s.y + SIZE * v1;
                    assert!(
                        body_left >= -0.5 && body_right <= h.width + 0.5,
                        "{w}x{h_px} [{u},{v}] {:?}: x=[{body_left},{body_right}]",
                        h.side
                    );
                    // At the very top row of the screen (y < 7 px), up to ~6 px of the top
                    // tail tip extends above y = 0 because the default BottomRight/BottomLeft
                    // pose keeps TIP[1] = 0.195 unchanged.
                    let top_allow = if ty < 7. { 6.5 } else { 0.5 };
                    assert!(
                        body_top >= -top_allow && body_bottom <= h.height + 0.5,
                        "{w}x{h_px} [{u},{v}] {:?}: y=[{body_top},{body_bottom}]",
                        h.side
                    );
                    for label_w in [55., 115.] {
                        let pill = h.pill(label_w);
                        assert!(
                            pill.x >= 0.
                                && pill.x + pill.width <= h.width
                                && pill.y >= 0.
                                && pill.y + pill.height <= h.height,
                            "{w}x{h_px} [{u},{v}] pill off screen: {pill:?}"
                        );
                        let covers_target = (pill.x..=pill.x + pill.width).contains(&tx)
                            && (pill.y..=pill.y + pill.height).contains(&ty);
                        assert!(
                            !covers_target,
                            "{w}x{h_px} [{u},{v}] pill covers target: {pill:?}"
                        );
                        let overlaps_body = pill.x < body_right
                            && pill.x + pill.width > body_left
                            && pill.y < body_bottom
                            && pill.y + pill.height > body_top;
                        assert!(
                            !overlaps_body,
                            "{w}x{h_px} [{u},{v}] pill overlaps body: {pill:?}"
                        );
                        let stop = h.input_regions(pill).stop.unwrap();
                        let r = stop.0;
                        assert!(
                            r.x >= 0.
                                && r.x + r.width <= h.width
                                && r.y >= 0.
                                && r.y + r.height <= h.height
                        );
                        assert!(!stop.contains(tx, ty));
                    }
                    match (u, v) {
                        (0, 0) | (500, 500) => assert_eq!(h.side, Side::BottomRight),
                        (1000, 0) => assert_eq!(h.side, Side::BottomLeft),
                        (0, 1000) => assert_eq!(h.side, Side::TopRight),
                        (1000, 1000) => assert_eq!(h.side, Side::TopLeft),
                        _ => {}
                    }
                }
            }
        }
    }
    #[test]
    fn stays_on_current_side_for_nearby_targets_and_stable_during_actions() {
        let mut h = HudState::new(1366, 768);
        h.reduced_motion = false;
        h.gnome = false;
        h.update(ControlState::idle(0));

        // Near right edge picks BottomLeft, then nearby interior target keeps BottomLeft.
        h.update(ControlState {
            points: vec![[990, 500]],
            ..event(1, "acting", "Click")
        });
        assert_eq!(h.side, Side::BottomLeft);
        h.tick(0.3);
        h.update(ControlState {
            points: vec![[920, 510]],
            ..event(2, "acting", "Click")
        });
        assert_eq!(h.side, Side::BottomLeft);

        // Moving to the left edge forces a flip to BottomRight.
        h.update(ControlState {
            points: vec![[20, 510]],
            ..event(3, "acting", "Click")
        });
        assert_eq!(h.side, Side::BottomRight);

        // Drag chooses one side upfront that fits both endpoints and never changes mid-drag.
        h.update(ControlState {
            points: vec![[980, 500], [980, 980]],
            ..event(4, "acting", "Drag")
        });
        assert_eq!(h.side, Side::TopLeft);
        for _ in 0..40 {
            h.tick(0.016);
            assert_eq!(h.side, Side::TopLeft);
        }

        // Freeze holds the chosen side and exact uniforms/sprite without changing.
        h.update(ControlState {
            points: vec![[1000, 500]],
            ..event(5, "acting", "Click")
        });
        h.tick(0.05);
        assert_eq!(h.side, Side::TopLeft);
        h.update(ControlState {
            freeze_epoch: 9,
            ..event(6, "observing", "")
        });
        let frozen_side = h.side;
        let frozen_uniforms = h.avatar.uniforms(104);
        let frozen_sprite = h.sprite();
        assert!(h.still() && !h.needs_redraw());
        h.tick(25.);
        assert_eq!(h.side, frozen_side);
        assert_eq!(h.avatar.uniforms(104), frozen_uniforms);
        assert_eq!(h.sprite(), frozen_sprite);

        // Returning to rest resets side to BottomRight.
        h.update(ControlState {
            phase: "done".into(),
            ..ControlState::idle(7)
        });
        assert_eq!(h.side, Side::BottomRight);

        // Reduced motion uses the exact same sides and sprite boxes without turning animation.
        for pt in [[0, 0], [1000, 0], [0, 1000], [1000, 1000], [500, 500]] {
            let mut normal = HudState::new(1366, 768);
            normal.reduced_motion = false;
            normal.gnome = false;
            normal.update(ControlState::idle(0));
            normal.update(ControlState {
                points: vec![pt],
                ..event(1, "acting", "Click")
            });
            for _ in 0..50 {
                normal.tick(0.016);
            }

            let mut reduced = HudState::new(1366, 768);
            reduced.reduced_motion = true;
            reduced.gnome = false;
            reduced.update(ControlState::idle(0));
            reduced.update(ControlState {
                points: vec![pt],
                ..event(1, "acting", "Click")
            });
            assert_eq!(reduced.side, normal.side);
            assert_eq!(reduced.sprite(), normal.sprite());
            assert!(
                (reduced.avatar.uniforms(104).params[0] - normal.avatar.uniforms(104).params[0])
                    .abs()
                    < 0.01
            );
        }
    }
}

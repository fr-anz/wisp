//! Avatar animation in seconds, independent of the presentation clock.
use bytemuck::{Pod, Zeroable};
use std::f32::consts::PI;

pub const SIZE: f32 = 104.;
pub const TIP: [f32; 2] = [0.18, 0.195];
pub const MINT: [u8; 3] = [108, 229, 181];
pub const SHADER: &str = include_str!("wisp.wgsl");
type Color = [f32; 4];

#[repr(C, align(16))]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
pub struct AvatarUniforms {
    /// Yaw, eye mode, physical side length, reserved.
    pub params: Color,
    pub body: Color,
    pub motion: Color,
    pub hand_a: Color,
    pub hand_b: Color,
    pub eyes: Color,
    pub eye_ratio: Color,
    pub tip: Color,
    pub lit: Color,
    pub mid: Color,
    pub shade: Color,
    pub shine: Color,
    pub ink: Color,
    pub rim: Color,
}
fn rgba([r, g, b]: [u8; 3]) -> Color {
    [r as f32 / 255., g as f32 / 255., b as f32 / 255., 1.]
}
pub fn shades(rgb: [u8; 3]) -> [Color; 6] {
    let c = rgba(rgb);
    let ink = rgba([12, 31, 23]);
    let rim = rgba([238, 246, 242]);
    if rgb == MINT {
        return [
            c,
            rgba([25, 151, 129]),
            rgba([17, 86, 85]),
            rgba([232, 253, 245]),
            ink,
            rim,
        ];
    }
    let mix = |to: f32, t: f32| {
        let mut out = c;
        for x in &mut out[..3] {
            *x += (to - *x) * t
        }
        out
    };
    let lum = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    if lum < 0.22 {
        [
            mix(1., 0.2),
            mix(1., 0.05),
            mix(0., 0.5),
            mix(1., 0.8),
            rim,
            ink,
        ]
    } else if lum > 0.78 {
        [c, mix(0.35, 0.38), mix(0.2, 0.62), [1.; 4], ink, [1.; 4]]
    } else {
        [c, mix(0.04, 0.36), mix(0.04, 0.62), mix(1., 0.78), ink, rim]
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Direction {
    #[default]
    Rest,
    N,
    NE,
    E,
    SE,
    S,
    SW,
    W,
    NW,
}
impl Direction {
    fn yaw(self, current: f32) -> f32 {
        use Direction::*;
        (match self {
            Rest => -0.6,
            S => 0.,
            SE => 1.,
            E => 2.,
            NE => 3.,
            N if current < 0. => -4.,
            N => 4.,
            SW => -1.,
            W => -2.,
            NW => -3.,
        }) * (PI / 4.)
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Face {
    #[default]
    Neutral,
    Curious,
    Surprised,
    Focused,
    Worried,
    Confused,
    Happy,
    Sleepy,
    Hurt,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pose {
    #[default]
    Hold,
    Idle,
    Fly,
    Press,
    RightPress,
    Drag,
    Scroll,
    Listening,
    Transcribing,
    Thinking,
    Waiting,
    Launch,
    Done,
    Error,
    Grabbed,
    Dragged,
    Dropped,
}
impl Face {
    fn channels(self) -> [f32; 8] {
        match self {
            Self::Neutral => [0.0, 0.098, 0.160, 0.0, 0.0, 0.0, 1.0, 1.0],
            Self::Curious => [0.0, 0.122, 0.190, 0.0, 0.03, 0.0, 1.0, 1.0],
            Self::Surprised => [0.0, 0.140, 0.150, 0.0, 0.05, 0.0, 1.0, 1.0],
            Self::Focused => [0.0, 0.122, 0.165, 0.0, 0.0, 0.05, 1.0, 1.0],
            Self::Worried => [0.0, 0.116, 0.170, 0.0, 0.0, -0.75, 1.0, 1.0],
            Self::Confused => [0.0, 0.130, 0.195, 0.0, 0.02, 0.0, 0.72, 0.5],
            Self::Happy => [1.0, 0.1, 0.1, 0.0, 0.0, 0.0, 1.0, 1.0],
            Self::Sleepy => [2.0, 0.1, 0.1, 0.0, -0.04, 0.0, 1.0, 1.0],
            Self::Hurt => [3.0, 0.1, 0.1, 0.0, 0.0, 0.0, 1.0, 1.0],
        }
    }
}
#[derive(Default)]
struct Target {
    face: Face,
    squash: f32,
    hover: f32,
    pitch: f32,
    roll: f32,
    tail: f32,
    gaze: [f32; 2],
    blink: f32,
    a: Option<[f32; 3]>,
    b: Option<[f32; 3]>,
}
#[derive(Debug, Clone, Copy, Default)]
pub struct Motion {
    pub pose: Pose,
    pub emotion: Option<Face>,
    pub direction: Direction,
    pub pointing: bool,
    pub strike: f32,
    pub level: f32,
    pub drag_x: f32,
    pub drag_y: f32,
    pub still: bool,
    pub reduced_motion: bool,
}
impl Motion {
    fn target(self, t: f32) -> Target {
        match self.pose {
            Pose::Hold => Target {
                face: Face::Neutral,
                ..Default::default()
            },
            Pose::Idle => Target {
                face: Face::Neutral,
                hover: if t < 1.4 {
                    0.07 * (t * PI / 1.4).sin().powi(2)
                } else {
                    0.0
                },
                gaze: [if t > 0.3 && t < 1.2 { 0.05 } else { 0.0 }, 0.0],
                blink: if t > 1.3 && t < 1.42 { 1.0 } else { 0.0 },
                ..Default::default()
            },
            Pose::Fly => Target {
                face: Face::Focused,
                squash: 0.10,
                pitch: 0.22,
                b: Some([0.62, 0.50, -0.20]),
                ..Default::default()
            },
            Pose::Press => Target {
                face: Face::Focused,
                b: Some([0.70, 0.62, 0.10]),
                ..Default::default()
            },
            Pose::RightPress => Target {
                face: Face::Curious,
                roll: 0.20,
                b: Some([0.74, 0.86, 0.20]),
                ..Default::default()
            },
            Pose::Drag => Target {
                face: Face::Focused,
                squash: -0.08,
                roll: 0.10,
                b: Some([0.50, 0.62, 0.52]),
                ..Default::default()
            },
            Pose::Scroll => Target {
                face: Face::Curious,
                squash: 0.12 * (t * 16.0).sin(),
                b: Some([0.74, 0.60 + 0.22 * (t * 16.0).sin(), 0.30]),
                ..Default::default()
            },
            Pose::Listening => Target {
                face: Face::Curious,
                roll: 0.20,
                hover: 0.04 * (t * 2.4).sin(),
                squash: 0.03 + 0.24 * self.level,
                a: Some([-0.60, 1.12, 0.22]),
                b: Some([0.70, 0.44 + 0.03 * (t * 2.4).sin(), 0.34]),
                ..Default::default()
            },
            Pose::Transcribing => Target {
                face: Face::Focused,
                pitch: 0.12,
                hover: 0.02 * (t * 5.0).sin(),
                a: Some([-0.46, 0.44 + 0.11 * (t * 14.0).sin(), 0.68]),
                b: Some([0.50, 0.44 - 0.11 * (t * 14.0).sin(), 0.66]),
                ..Default::default()
            },
            Pose::Thinking => Target {
                face: Face::Confused,
                roll: -0.16 + 0.10 * (t * 1.9).sin(),
                hover: 0.05 * (t * 2.6).sin(),
                gaze: [0.05 * (t * 1.3).sin(), 0.05],
                a: Some([-0.70, 0.60, 0.30]),
                b: Some([0.30, 0.34, 0.74]),
                ..Default::default()
            },
            Pose::Waiting => Target {
                face: Face::Sleepy,
                squash: -0.07 + 0.03 * (t * 1.6).sin(),
                hover: -0.05,
                pitch: 0.14,
                a: Some([-0.62, 0.36, 0.36]),
                b: Some([0.60, 0.32, 0.38]),
                ..Default::default()
            },
            Pose::Launch => Target {
                face: Face::Surprised,
                squash: 0.12,
                hover: 0.10 * (t * 6.0).sin().abs(),
                a: Some([-0.72, 1.14, 0.20]),
                b: Some([0.76, 1.10, 0.10]),
                ..Default::default()
            },
            Pose::Done => Target {
                face: Face::Happy,
                hover: 0.16 * (t * 7.0).sin().abs() * (-t * 1.6).exp(),
                roll: 0.12 * (t * 7.0).sin() * (-t).exp() + 0.05,
                squash: 0.05,
                a: Some([-0.72, 1.12, 0.20]),
                b: Some([0.76, 1.08, 0.10]),
                ..Default::default()
            },
            Pose::Error => Target {
                face: Face::Hurt,
                roll: -0.12 + 0.16 * (t * 26.0).sin() * (-t * 4.0).exp(),
                squash: -0.10,
                hover: -0.05,
                a: Some([-0.66, 0.36, 0.40]),
                b: Some([0.62, 0.30, 0.42]),
                ..Default::default()
            },
            Pose::Grabbed => {
                let k = (t / 0.26).min(1.);
                Target {
                    face: Face::Surprised,
                    squash: 0.22 + 0.08 * (k * PI).sin() - 0.06 * k,
                    hover: 0.07 * (1.0 - k) - 0.05 * k,
                    pitch: -0.12 * (1.0 - k),
                    roll: -0.10 * (-t * 9.0).exp(),
                    tail: -0.10 * (k * PI).sin(),
                    gaze: [0.0, 0.06],
                    a: Some([-0.74 + 0.14 * k, 1.00 - 0.56 * k, 0.22]),
                    b: Some([0.74 - 0.16 * k, 0.94 - 0.54 * k, 0.18]),
                    ..Default::default()
                }
            }
            Pose::Dragged => {
                let dx = self.drag_x.clamp(-1., 1.);
                let dy = self.drag_y.clamp(-1., 1.);
                let speed = dx.hypot(dy).min(1.);
                let sway = (0.02 + 0.045 * speed) * (t * 3.4).sin();
                let dangle = (0.015 + 0.03 * speed) * (t * 3.0).sin();
                let lift = 0.13 * dy.max(0.0);
                Target {
                    face: Face::Worried,
                    squash: 0.18 - 0.06 * dy + 0.03 * speed,
                    hover: -0.10 + 0.06 * dy + 0.012 * (t * 2.2).sin(),
                    pitch: -0.18 * dy - 0.06 * speed,
                    roll: 0.28 * dx + sway,
                    tail: -0.52 * dx - 0.04 * (t * 2.4).sin(),
                    gaze: [-0.06 * dx, 0.04 - 0.03 * dy],
                    blink: if (t % 3.6) > 3.48 { 1.0 } else { 0.0 },
                    a: Some([-0.52 - 0.18 * dx, 0.24 + lift + dangle, 0.22 - 0.10 * speed]),
                    b: Some([0.50 - 0.18 * dx, 0.20 + lift - dangle, 0.24 - 0.10 * speed]),
                }
            }
            Pose::Dropped => {
                if t >= 0.64 {
                    return Target::default();
                }
                let env = (-t * 6.0).exp() * (1.0 - (t / 0.64).powi(4));
                let bounce = env * (t * 17.5).cos();
                let wobble = env * (t * 19.0).sin();
                let splat = (-t * 7.5).exp() * (1.0 - t / 0.64);
                Target {
                    face: if t < 0.20 { Face::Hurt } else { Face::Neutral },
                    squash: -0.25 * bounce,
                    hover: -0.12 * env * (t * 14.0).cos(),
                    pitch: 0.16 * env * (t * 13.0).cos(),
                    roll: 0.22 * wobble,
                    tail: -0.18 * wobble,
                    a: Some([
                        -0.72 - 0.10 * splat,
                        0.80 - 0.44 * splat + 0.08 * wobble,
                        0.30 + 0.06 * splat,
                    ]),
                    b: Some([
                        0.70 + 0.10 * splat,
                        0.46 - 0.18 * splat - 0.08 * wobble,
                        0.32 + 0.06 * splat,
                    ]),
                    ..Default::default()
                }
            }
        }
    }
}

const RATE: [f32; 21] = [
    34., 30., 20., 26., 24., 16., 46., 46., 24., 24., 24., 24., 24., 24., 40., 40., 30., 30., 40.,
    40., 40.,
];
const DAMPING: [f32; 21] = [
    0.75, 0.42, 0.6, 0.6, 0.42, 0.3, 0.7, 1., 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.7, 0.7, 0.8, 0.8, 1.,
    1., 1.,
];
impl Motion {
    fn goal(self, t: f32, current: f32) -> ([f32; 21], Face) {
        let hold = self.still || self.pose == Pose::Hold;
        let p = if hold {
            Target::default()
        } else {
            self.target(t)
        };
        let face = if self.still {
            Face::Neutral
        } else {
            self.emotion.unwrap_or(p.face)
        };
        let f = if hold { Face::Neutral } else { face }.channels();
        let [ax, ay, az] = p.a.unwrap_or([-0.72, 0.80, 0.30]);
        let [bx, by, bz] = p.b.unwrap_or([0.70, 0.46, 0.32]);
        let press = if hold { 0. } else { self.strike };
        let yaw = if hold {
            Direction::Rest
        } else {
            self.direction
        }
        .yaw(current);
        (
            [
                yaw,
                p.squash - 0.20 * press,
                p.hover,
                p.pitch,
                p.roll,
                p.tail,
                0.05 * press,
                self.pointing as u8 as f32,
                ax,
                ay,
                az,
                bx,
                by,
                bz,
                f[1],
                f[2] * (1. - 0.9 * p.blink),
                f[3] + p.gaze[0],
                f[4] + p.gaze[1],
                f[5],
                f[6],
                f[7],
            ],
            face,
        )
    }
}
pub struct Avatar {
    pub color: [u8; 3],
    motion: Motion,
    now: [f32; 21],
    speed: [f32; 21],
    face: Face,
    clock: f32,
    elapsed: f32,
}
impl Default for Avatar {
    fn default() -> Self {
        let motion = Motion::default();
        Self {
            color: MINT,
            motion,
            now: motion.goal(0., 0.).0,
            speed: [0.; 21],
            face: Face::Neutral,
            clock: 0.,
            elapsed: 0.,
        }
    }
}
impl Avatar {
    pub fn restart(&mut self) {
        self.elapsed = 0.;
    }
    pub fn settle(&mut self, motion: Motion) {
        self.motion = motion;
        self.restart();
        (self.now, self.face) = motion.goal(0., self.now[0]);
        self.speed = [0.; 21];
    }
    pub fn step(&mut self, motion: Motion, dt: f32) {
        if motion.still || motion.reduced_motion {
            self.settle(motion);
            return;
        }
        if self.motion.pose != motion.pose {
            self.restart()
        }
        self.motion = motion;
        let dt = dt.clamp(0., 0.05);
        self.clock += dt;
        self.elapsed += dt;
        let (mut target, face) = motion.goal(self.elapsed, self.now[0]);
        self.face = face;
        target[5] += (-self.speed[0] * 0.02).clamp(-0.2, 0.2) + 0.06 * (self.clock * 3.).sin();
        let n = (dt * 240.).ceil().max(1.) as usize;
        let h = dt / n as f32;
        for i in 0..21 {
            let w = RATE[i];
            let c = 2. * DAMPING[i] * w;
            let x = &mut self.now[i];
            let v = &mut self.speed[i];
            for _ in 0..n {
                *v = (*v + w * w * h * (target[i] - *x)) / (1. + c * h);
                *x += *v * h;
            }
        }
        let swing = if matches!(motion.pose, Pose::Grabbed | Pose::Dragged | Pose::Dropped) {
            0.38
        } else {
            0.28
        };
        self.now[1] = self.now[1].clamp(-0.3, 0.35);
        self.now[5] = self.now[5].clamp(-swing, swing);
    }
    pub fn uniforms(&self, size_px: u32) -> AvatarUniforms {
        let s = self.now;
        let [lit, mid, shade, shine, ink, rim] = shades(self.color);
        AvatarUniforms {
            params: [s[0], self.face.channels()[0], size_px as f32, 0.],
            body: [s[1], s[2], s[3], s[4]],
            motion: [s[5], s[6], s[7], s[18]],
            hand_a: [s[8], s[9], s[10], 0.],
            hand_b: [s[11], s[12], s[13], 0.],
            eyes: [s[14], s[15], s[16], s[17]],
            eye_ratio: [s[19], s[20], 0., 0.],
            tip: [TIP[0], TIP[1], 0., 0.],
            lit,
            mid,
            shade,
            shine,
            ink,
            rim,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn palette_and_turn() {
        let dark = shades([17, 34, 51]);
        let mint = shades(MINT);
        assert_eq!(mint[1], rgba([25, 151, 129]));
        assert_eq!(dark[4], mint[5]);
        assert_eq!(dark[5], mint[4]);
        assert_eq!(shades([245; 3])[5], [1.; 4]);
        assert_eq!(shades([100; 3])[4], mint[4]);
        assert_eq!(Direction::N.yaw(-0.1), -PI);
        assert_eq!(Direction::N.yaw(0.), PI);
    }
    #[test]
    fn every_pose_remains_bounded() {
        use Pose::*;
        let mut avatar = Avatar::default();
        for pose in [
            Hold,
            Idle,
            Fly,
            Press,
            RightPress,
            Drag,
            Scroll,
            Listening,
            Transcribing,
            Thinking,
            Waiting,
            Launch,
            Done,
            Error,
            Grabbed,
            Dragged,
            Dropped,
        ] {
            for _ in 0..80 {
                avatar.step(
                    Motion {
                        pose,
                        level: 1.,
                        drag_x: -1.,
                        drag_y: 1.,
                        direction: Direction::N,
                        ..Default::default()
                    },
                    0.05,
                );
                assert!(avatar.now.iter().all(|v| v.is_finite()));
                assert!(avatar.now[5].abs() <= 0.38);
                assert!((-0.3..=0.35).contains(&avatar.now[1]));
            }
        }
    }
    #[test]
    fn still_overrides_expression_and_spring_history() {
        let mut a = Avatar::default();
        let hold = a.uniforms(104);
        let mut m = Motion {
            pose: Pose::Done,
            emotion: Some(Face::Happy),
            strike: 1.,
            direction: Direction::NW,
            ..Default::default()
        };
        a.step(m, 0.05);
        assert_eq!(a.uniforms(104).params[1], 1.);
        m.still = true;
        a.step(m, 0.05);
        assert_eq!(a.uniforms(104), hold);
        assert_eq!(a.speed, [0.; 21]);
    }
}

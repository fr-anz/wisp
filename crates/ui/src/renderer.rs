//! Both backends render only the physical avatar square, in premultiplied RGBA.
use crate::avatar::{AvatarUniforms, SHADER};
use anyhow::{Result, ensure};
use wgpu as gpu;

#[derive(Default)]
struct Cache {
    key: Option<AvatarUniforms>,
    pixels: Vec<u8>,
}

pub struct WgpuAvatarRenderer {
    device: gpu::Device,
    queue: gpu::Queue,
    pipeline: gpu::RenderPipeline,
    group: gpu::BindGroup,
    uniform: gpu::Buffer,
    target: Option<Readback>,
    cache: Cache,
}
struct Readback {
    texture: gpu::Texture,
    buffer: gpu::Buffer,
    stride: u32,
}
const FORMAT: gpu::TextureFormat = gpu::TextureFormat::Rgba8Unorm;
impl Readback {
    fn new(device: &gpu::Device, size: u32) -> Self {
        let stride = (4 * size).next_multiple_of(gpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let texture = device.create_texture(&gpu::TextureDescriptor {
            label: None,
            size: gpu::Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: gpu::TextureDimension::D2,
            format: FORMAT,
            usage: gpu::TextureUsages::RENDER_ATTACHMENT | gpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let buffer = device.create_buffer(&gpu::BufferDescriptor {
            label: None,
            size: u64::from(stride) * u64::from(size),
            usage: gpu::BufferUsages::COPY_DST | gpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            texture,
            buffer,
            stride,
        }
    }
}
impl WgpuAvatarRenderer {
    pub async fn new() -> Result<Self> {
        ensure!(
            std::env::var_os("WISP_HUD_SOFTWARE").as_deref() != Some("1".as_ref()),
            "software requested"
        );
        let instance = gpu::Instance::new(gpu::InstanceDescriptor {
            backends: gpu::Backends::VULKAN,
            ..gpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = instance.request_adapter(&Default::default()).await?;
        let (device, queue) = adapter.request_device(&Default::default()).await?;
        let scope = device.push_error_scope(gpu::ErrorFilter::Validation);
        let module = device.create_shader_module(gpu::ShaderModuleDescriptor {
            label: Some("Wisp"),
            source: gpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&gpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            vertex: gpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(gpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(FORMAT.into())],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        if let Some(error) = scope.pop().await {
            return Err(error.into());
        }
        let uniform = device.create_buffer(&gpu::BufferDescriptor {
            label: None,
            size: size_of::<AvatarUniforms>() as u64,
            usage: gpu::BufferUsages::UNIFORM | gpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let group = device.create_bind_group(&gpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[gpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });
        Ok(Self {
            device,
            queue,
            pipeline,
            group,
            uniform,
            target: None,
            cache: Cache::default(),
        })
    }
    pub fn render(&mut self, u: &AvatarUniforms) -> Result<&[u8]> {
        if self.cache.key != Some(*u) {
            self.draw(u)?
        }
        Ok(&self.cache.pixels)
    }
    fn draw(&mut self, u: &AvatarUniforms) -> Result<()> {
        let size = u.params[2] as u32;
        ensure!(
            (1..=self.device.limits().max_texture_dimension_2d).contains(&size),
            "invalid sprite size"
        );
        if self
            .target
            .as_ref()
            .is_none_or(|t| t.texture.width() != size)
        {
            self.target = Some(Readback::new(&self.device, size))
        }
        let target = self.target.as_ref().unwrap();
        self.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(u));
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let view = target.texture.create_view(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&gpu::RenderPassDescriptor {
                color_attachments: &[Some(gpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: gpu::Operations {
                        load: gpu::LoadOp::Clear(gpu::Color::TRANSPARENT),
                        store: gpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.group, &[]);
            pass.draw(0..3, 0..1);
        }
        encoder.copy_texture_to_buffer(
            target.texture.as_image_copy(),
            gpu::TexelCopyBufferInfo {
                buffer: &target.buffer,
                layout: gpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target.stride),
                    rows_per_image: None,
                },
            },
            target.texture.size(),
        );
        let index = self.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        let slice = target.buffer.slice(..);
        slice.map_async(gpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        self.device.poll(gpu::PollType::Wait {
            submission_index: Some(index),
            timeout: Some(std::time::Duration::from_secs(5)),
        })?;
        rx.recv()??;
        self.cache.pixels.clear();
        for row in slice
            .get_mapped_range()?
            .chunks_exact(target.stride as usize)
        {
            self.cache
                .pixels
                .extend_from_slice(&row[..size as usize * 4]);
        }
        target.buffer.unmap();
        self.cache.key = Some(*u);
        Ok(())
    }
}
#[test]
fn shader_layout() {
    use wgpu::naga::{front::wgsl, valid::*};
    let m = wgsl::parse_str(SHADER).unwrap_or_else(|e| panic!("{}", e.emit_to_string(SHADER)));
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&m)
        .unwrap();
    let (_, var) = m
        .global_variables
        .iter()
        .find(|(_, v)| v.binding.is_some())
        .unwrap();
    let gpu::naga::TypeInner::Struct { span, .. } = m.types[var.ty].inner else {
        panic!()
    };
    assert_eq!(span as usize, size_of::<AvatarUniforms>());
    assert_eq!(align_of::<AvatarUniforms>(), 16);
}

// Keep the same component order and operations as wisp.wgsl.
#[derive(Copy, Clone)]
struct V(f32, f32, f32);
impl std::ops::Add for V {
    type Output = Self;
    fn add(self, b: Self) -> Self {
        V(self.0 + b.0, self.1 + b.1, self.2 + b.2)
    }
}
impl std::ops::Sub for V {
    type Output = Self;
    fn sub(self, b: Self) -> Self {
        V(self.0 - b.0, self.1 - b.1, self.2 - b.2)
    }
}
impl std::ops::Mul<f32> for V {
    type Output = Self;
    fn mul(self, b: f32) -> Self {
        V(self.0 * b, self.1 * b, self.2 * b)
    }
}
impl V {
    fn rgb(c: [f32; 4]) -> Self {
        V(c[0], c[1], c[2])
    }
    fn dot(self, b: Self) -> f32 {
        self.0 * b.0 + self.1 * b.1 + self.2 * b.2
    }
    fn cross(self, b: Self) -> Self {
        V(
            self.1 * b.2 - self.2 * b.1,
            self.2 * b.0 - self.0 * b.2,
            self.0 * b.1 - self.1 * b.0,
        )
    }
    fn len(self) -> f32 {
        self.dot(self).sqrt()
    }
    fn unit(self) -> Self {
        self * (1. / self.len())
    }
    fn mix(self, b: Self, t: f32) -> Self {
        self * (1. - t) + b * t
    }
    fn rx(self, (s, c): (f32, f32)) -> Self {
        V(self.0, c * self.1 - s * self.2, s * self.1 + c * self.2)
    }
    fn ry(self, (s, c): (f32, f32)) -> Self {
        V(c * self.0 + s * self.2, self.1, -s * self.0 + c * self.2)
    }
    fn rz(self, (s, c): (f32, f32)) -> Self {
        V(c * self.0 - s * self.1, s * self.0 + c * self.1, self.2)
    }
    fn spin(self, f: Self, (s, c): (f32, f32)) -> Self {
        self * c + f.cross(self) * s + f * f.dot(self) * (1. - c)
    }
}
fn smooth(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0., 1.);
    t * t * (3. - 2. * t)
}
fn smin(a: f32, b: f32, k: f32) -> f32 {
    let h = (k - (a - b).abs()).max(0.) / k;
    a.min(b) - h * h * k * 0.25
}
fn ellipsoid(p: V, r: V) -> f32 {
    let k = V(p.0 / r.0, p.1 / r.1, p.2 / r.2).len();
    k * (k - 1.)
        / V(p.0 / (r.0 * r.0), p.1 / (r.1 * r.1), p.2 / (r.2 * r.2))
            .len()
            .max(1e-6)
}
fn cone(p: V, a: V, b: V, r1: f32, r2: f32) -> f32 {
    let ba = b - a;
    let pa = p - a;
    let l2 = ba.dot(ba);
    let rr = r1 - r2;
    let a2 = l2 - rr * rr;
    let il2 = 1. / l2;
    let y = pa.dot(ba);
    let z = y - l2;
    let v = pa * l2 - ba * y;
    let x2 = v.dot(v);
    let y2 = y * y * l2;
    let z2 = z * z * l2;
    let k = rr.signum() * rr * rr * x2;
    if z.signum() * a2 * z2 > k {
        return (x2 + z2).sqrt() * il2 - r2;
    }
    if y.signum() * a2 * y2 < k {
        return (x2 + y2).sqrt() * il2 - r1;
    }
    ((x2 * a2 * il2).max(0.).sqrt() + y * rr) * il2 - r1
}
fn tail(p: V, a: V, b: V, r1: f32, r2: f32, bend: f32) -> f32 {
    let len = (b - a).len();
    let d = (b - a) * (1. / len);
    let s = ((p - a).dot(d) / len).clamp(0., 1.3);
    cone(p - V(0., -d.2, d.1) * (bend * s * s), a, b, r1, r2)
}
fn mitten(p: V) -> f32 {
    let d = smin(
        ellipsoid(p - V(0., 0.038, 0.), V(0.138, 0.122, 0.124)),
        ellipsoid(p - V(-0.07, -0.06, 0.015), V(0.072, 0.088, 0.080)),
        0.044,
    );
    smin(
        d,
        ellipsoid(p - V(0.07, -0.052, 0.015), V(0.072, 0.086, 0.080)),
        0.044,
    )
}
const FOV: f32 = 0.3333;
const NEAR: f32 = 2.3;
const FAR: f32 = 6.2;
const TILE: usize = 8;
const EYE: V = V(0., 2.38, 3.85);
const HEART: V = V(0., 0.72, 0.);
const RIGHT: V = V(1., 0., 0.);
const LIGHT: V = V(-0.4575, 0.6691, 0.5856);
type Rotation = (f32, f32);
struct Scene<'a> {
    u: &'a AvatarUniforms,
    fwd: V,
    up: V,
    shift: V,
    wide: f32,
    tall: f32,
    a: V,
    b: V,
    finger_a: V,
    finger_b: V,
    roll: Rotation,
    yaw: Rotation,
    pitch: Rotation,
    ay: Rotation,
    az: Rotation,
    by: Rotation,
    bz: Rotation,
}
impl<'a> Scene<'a> {
    fn new(u: &'a AvatarUniforms) -> Self {
        let fwd = (V(0., 0.84, -0.05) - EYE).unit();
        let up = RIGHT.cross(fwd).unit();
        let tall = 1. + u.body[0];
        let wide = 1. / tall.sqrt();
        let dir = (RIGHT * u.tip[2] + up * u.tip[3]).unit();
        let back = dir * -1.;
        let shift = V(0., u.body[1], 0.) + dir * (std::f32::consts::SQRT_2 * u.motion[1]);
        let tip = EYE
            + (fwd + RIGHT * ((u.tip[0] * 2. - 1.) * FOV) + up * ((1. - u.tip[1] * 2.) * FOV))
                * 3.9;
        let palm = tip + back * 0.36;
        let yaw = u.params[0];
        let roll = u.body[3];
        let pitch = u.body[2];
        let pa = u.hand_a[3];
        let pb = u.hand_b[3];
        let world = |p: V| {
            let p = p - HEART;
            V(p.0 * wide, p.1 * tall, p.2 * wide)
                .rx(pitch.sin_cos())
                .ry(yaw.sin_cos())
                .spin(fwd, roll.sin_cos())
                + HEART
                + shift
        };
        let a = world(V::rgb(u.hand_a)).mix(palm, pa);
        let b = world(V::rgb(u.hand_b)).mix(palm, pb);
        let az_point = u.tip[3].atan2(-u.tip[2]);
        let bz_point = (-u.tip[3]).atan2(u.tip[2]);
        Self {
            u,
            fwd,
            up,
            shift,
            wide,
            tall,
            a,
            b,
            finger_a: a.mix(tip + back * 0.060, pa),
            finger_b: b.mix(tip + back * 0.060, pb),
            roll: (-roll).sin_cos(),
            yaw: (-yaw).sin_cos(),
            pitch: (-pitch).sin_cos(),
            ay: (-yaw * (1. - pa)).sin_cos(),
            az: (0.31 * (1. - pa) + az_point * pa).sin_cos(),
            by: (-yaw * (1. - pb)).sin_cos(),
            bz: ((-0.24 - roll) * (1. - pb) + bz_point * pb).sin_cos(),
        }
    }
    fn body(&self, p: V) -> V {
        let p = (p - HEART - self.shift)
            .spin(self.fwd, self.roll)
            .ry(self.yaw)
            .rx(self.pitch);
        V(p.0 / self.wide, p.1 / self.tall, p.2 / self.wide) + HEART
    }
    fn map(&self, w: V) -> (f32, bool) {
        let p = self.body(w);
        let bend = self.u.motion[0];
        let d = ellipsoid(p - V(0., 0.72, 0.10), V(0.55, 0.52, 0.55));
        let d = smin(
            d,
            tail(
                p,
                V(0., 0.76, 0.04),
                V(bend, 1.56, -0.68),
                0.49,
                0.020,
                0.14,
            ),
            0.14,
        );
        let body = smin(
            d,
            tail(
                p,
                V(0.12, 0.76, -0.10),
                V(0.40 + bend * 1.35, 1.36, -0.74),
                0.25,
                0.017,
                0.09,
            ),
            0.10,
        ) * 0.72;
        let loose = ellipsoid(
            (p - V(0.40 + bend * 0.6, 0.94, -0.70)).rx((-0.873_f32).sin_cos()),
            V(0.060, 0.066, 0.225),
        ) * 0.8;
        let mut a = mitten((w - self.a).ry(self.ay).rz(self.az));
        if self.u.hand_a[3] > 0.02 {
            a = smin(a, cone(w, self.a, self.finger_a, 0.10, 0.026), 0.06);
        }
        let mut b = mitten((w - self.b).ry(self.by).rz(self.bz));
        if self.u.hand_b[3] > 0.02 {
            b = smin(b, cone(w, self.b, self.finger_b, 0.10, 0.026), 0.06);
        }
        let loose = loose.min(a.min(b));
        (body.min(loose), body < loose)
    }
    fn normal(&self, p: V) -> V {
        let e = 0.002;
        let offset = |v: V| v * self.map(p + v).0;
        (offset(V(e, -e, -e)) + offset(V(-e, -e, e)) + offset(V(-e, e, -e)) + offset(V(e, e, e)))
            .unit()
    }
    fn eye(&self, p: V, side: f32) -> f32 {
        let u = self.u;
        let x = p.0 - (side * 0.205 + u.eyes[2]);
        let y = p.1 - (0.83 + u.eyes[3]);
        let mode = u.params[1];
        if mode > 2.5 {
            let q = V(x * side + 0.055, y.abs(), 0.);
            let e = V(0.13, 0.115, 0.);
            return (q - e * (q.dot(e) / e.dot(e)).clamp(0., 1.)).len() - 0.036;
        }
        if mode > 0.5 {
            let y = if mode < 1.5 { y } else { -y } + 0.05;
            return (((x * x + y * y).sqrt() - 0.105).abs() - 0.036).max(-y - 0.005);
        }
        let radius = |i: usize| u.eyes[i] * if side > 0. { 1. } else { u.eye_ratio[i] };
        let (rx, ry) = (radius(0), radius(1));
        let d = (V(x / rx, y / ry, 0.).len() - 1.) * rx.min(ry);
        if u.motion[3].abs() > 0.01 {
            d.max(y - ry * 0.50 - x * side * u.motion[3])
        } else {
            d
        }
    }
    fn ray(&self, x: f32, y: f32) -> V {
        (self.fwd + RIGHT * ((x * 2. - 1.) * FOV) + self.up * ((1. - y * 2.) * FOV)).unit()
    }
    /// Whether no ray through one tile can touch the mascot or its outline.
    /// One wide ray stands in for all of them.
    fn empty(&self, x: usize, y: usize) -> bool {
        let size = self.u.params[2];
        let half = TILE as f32 / 2.;
        let ray = self.ray((x as f32 + half) / size, (y as f32 + half) / size);
        // Unnormalized rays sit at least one unit out, so this bounds their spread per unit.
        let spread = 2. * FOV * TILE as f32 / size * std::f32::consts::FRAC_1_SQRT_2;
        let outline = 0.05 + FAR * FOV / size;
        let mut t = NEAR;
        while t <= FAR {
            let step = (self.map(EYE + ray * t).0 - t * spread - outline) * 0.9;
            if step < 0.01 {
                return false;
            }
            t += step
        }
        true
    }
    fn sample(&self, x: f32, y: f32) -> [f32; 4] {
        let u = self.u;
        let pixels = u.params[2];
        let ray = self.ray(x, y);
        let mut t = NEAR;
        let mut nearest = 1e4;
        let mut nearest_t = 4.;
        for _ in 0..56 {
            let w = EYE + ray * t;
            let (dist, body) = self.map(w);
            if dist < nearest {
                nearest = dist;
                nearest_t = t
            }
            if dist < 0.003 {
                let n = self.normal(w);
                let p = self.body(w);
                let light = n.dot(LIGHT);
                let mut c = V::rgb(if light > 0.42 {
                    u.lit
                } else if light > -0.02 {
                    u.mid
                } else {
                    u.shade
                });
                if body {
                    if light > 0.42
                        && n.dot((LIGHT - ray).unit()) > 0.988
                        && p.1 > 0.95
                        && p.1 < 1.25
                        && p.2 > -0.2
                    {
                        c = V::rgb(u.shine)
                    }
                    if p.2 > 0.25 {
                        let px = 2. * nearest_t * FOV / pixels;
                        c = V::rgb(u.ink)
                            .mix(c, smooth(-px, px, self.eye(p, 1.).min(self.eye(p, -1.))))
                    }
                }
                return [c.0, c.1, c.2, 1.];
            }
            t += dist * 0.92;
            if t > FAR {
                break;
            }
        }
        let px = 2. * nearest_t * FOV / pixels;
        let a = 1. - smooth(0.046 - px, 0.046 + px * 0.5, nearest);
        let k = 1. - smooth(0.022 - px, 0.022 + px, nearest);
        let c = V::rgb(u.rim).mix(V::rgb(u.ink), k) * a;
        [c.0, c.1, c.2, a]
    }
    fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
        let mut sum = [0.; 4];
        let size = self.u.params[2];
        for (dx, dy) in [
            (-0.125, -0.375),
            (0.375, -0.125),
            (-0.375, 0.125),
            (0.125, 0.375),
        ] {
            let sample = self.sample(
                (x as f32 + 0.5) / size + dx * (1. / size),
                (y as f32 + 0.5) / size + dy * (1. / size),
            );
            for i in 0..4 {
                sum[i] += sample[i]
            }
        }
        sum.map(|v| (v * 0.25 * 255.).round() as u8)
    }
}
#[derive(Default)]
pub struct CpuAvatarRenderer(Cache);
impl CpuAvatarRenderer {
    pub fn render(&mut self, u: &AvatarUniforms) -> &[u8] {
        if self.0.key != Some(*u) {
            let scene = &Scene::new(u);
            let n = u.params[2] as usize;
            self.0.pixels.resize(n * n * 4, 0);
            let workers = std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(8);
            let rows = n.div_ceil(workers).next_multiple_of(TILE);
            std::thread::scope(|scope| {
                for (i, band) in self.0.pixels.chunks_mut((rows * n * 4).max(1)).enumerate() {
                    scope.spawn(move || {
                        let mut empty = vec![false; n.div_ceil(TILE)];
                        for (j, line) in band.chunks_exact_mut(n * 4).enumerate() {
                            let y = i * rows + j;
                            if j % TILE == 0 {
                                for (k, tile) in empty.iter_mut().enumerate() {
                                    *tile = scene.empty(k * TILE, y)
                                }
                            }
                            for (x, p) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                                *p = if empty[x / TILE] {
                                    [0; 4]
                                } else {
                                    scene.pixel(x, y)
                                }
                            }
                        }
                    });
                }
            });
            self.0.key = Some(*u);
        }
        &self.0.pixels
    }
}
pub enum AvatarRenderer {
    Gpu(Box<WgpuAvatarRenderer>),
    Software(Box<CpuAvatarRenderer>),
}
impl AvatarRenderer {
    pub async fn new() -> Self {
        match WgpuAvatarRenderer::new().await {
            Ok(g) => Self::Gpu(Box::new(g)),
            Err(_) => Self::software(),
        }
    }
    pub fn software() -> Self {
        Self::Software(Box::default())
    }
    pub fn render(&mut self, u: &AvatarUniforms) -> &[u8] {
        if let Self::Gpu(g) = self
            && g.cache.key != Some(*u)
            && g.draw(u).is_err()
        {
            *self = Self::software()
        }
        match self {
            Self::Gpu(g) => &g.cache.pixels,
            Self::Software(c) => c.render(u),
        }
    }
}
#[tokio::test]
async fn vulkan_parity() {
    use crate::avatar::*;
    if std::env::var("WISP_HUD_SOFTWARE").as_deref() == Ok("1") {
        assert!(matches!(
            AvatarRenderer::new().await,
            AvatarRenderer::Software(_)
        ));
        return;
    }
    let mut gpu = match WgpuAvatarRenderer::new().await {
        Ok(g) => g,
        Err(e) if e.is::<wgpu::RequestAdapterError>() => {
            eprintln!("Skipped Vulkan: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let mut cpu = CpuAvatarRenderer::default();
    let mut avatar = Avatar::default();
    for (pose, side, pointing) in [
        (Pose::Hold, Side::BottomRight, false),
        (Pose::Press, Side::BottomRight, true),
        (Pose::Press, Side::BottomLeft, true),
        (Pose::Press, Side::TopRight, true),
        (Pose::Press, Side::TopLeft, true),
        (Pose::Done, Side::BottomRight, false),
    ] {
        avatar.settle(Motion {
            pose,
            side,
            pointing,
            ..Default::default()
        });
        let u = avatar.uniforms(104);
        let a = gpu.render(&u).unwrap();
        let b = cpu.render(&u);
        let diff = a
            .iter()
            .zip(b)
            .map(|(x, y)| x.abs_diff(*y) as usize)
            .sum::<usize>() as f32
            / b.len() as f32;
        eprintln!("{pose:?} {side:?} MAE {diff}");
        assert_eq!(a.len(), b.len());
        assert!(diff <= 3.);
    }
}

pub use crate::hud_state::InputRegions;
use crate::{
    avatar::{SIZE, shades},
    hud_state::{HitRect, HudState, Point},
};
use tiny_skia::{FillRule, LineCap, Paint, PathBuilder, Pixmap, PixmapRef, Stroke, Transform};

type Rgb = [u8; 3];
const TEXT: Rgb = [238, 246, 242];
const GLASS: Rgb = [8, 21, 15];
const ALERT: Rgb = [255, 160, 154];

const MAX_REPLY_WIDTH: f32 = 340.;

struct Typeface(fontdue::Font);
impl Typeface {
    fn system() -> Self {
        [
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
            "/usr/share/fonts/adwaita-sans-fonts/AdwaitaSans-Regular.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Bold.ttf",
            "/usr/share/fonts/liberation-sans-fonts/LiberationSans-Bold.ttf",
            "/usr/share/fonts/google-noto-sans-fonts/NotoSans-Regular.ttf",
        ]
        .iter()
        .find_map(|p| fontdue::Font::from_bytes(std::fs::read(p).ok()?, Default::default()).ok())
        .map_or_else(Self::bundled, Self)
    }
    /// The settings app's own font, for systems that keep fonts elsewhere.
    fn bundled() -> Self {
        let fonts = egui::FontDefinitions::default();
        let data: &[u8] = (*fonts.font_data["Ubuntu-Light"].font).as_ref();
        Self(fontdue::Font::from_bytes(data, Default::default()).expect("bundled font"))
    }
    fn advance(&self, c: char, px: f32) -> f32 {
        self.0.metrics(c, px).advance_width
    }
    fn width(&self, s: &str, px: f32) -> f32 {
        s.chars().map(|c| self.advance(c, px)).sum()
    }
    fn reply_lines(&self, reply: &str, width: f32) -> Vec<String> {
        self.lines(reply, 14., width - 32., 5)
    }

    fn lines(&self, s: &str, px: f32, width: f32, max: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut line = String::new();
        let mut w = 0.;
        for c in s.chars() {
            let a = self.advance(c, px);
            if c == '\n' || w + a > width {
                if out.len() + 1 == max {
                    let dots = self.advance('…', px);
                    while w + dots > width {
                        let Some(last) = line.pop() else { break };
                        w -= self.advance(last, px)
                    }
                    line.push('…');
                    break;
                }
                let rest = if c != '\n' && !c.is_whitespace() {
                    line.rfind(' ')
                        .map(|i| line.split_off(i + 1))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                out.push(line);
                line = rest;
                w = self.width(&line, px);
                if c.is_whitespace() {
                    continue;
                }
            }
            line.push(c);
            w += a;
        }
        out.push(line);
        out
    }
}
struct Canvas<'a> {
    image: Pixmap,
    font: &'a Typeface,
    scale: f32,
}
fn paint([r, g, b]: Rgb, alpha: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(r, g, b, alpha);
    p
}
impl Canvas<'_> {
    fn transform(&self) -> Transform {
        Transform::from_scale(self.scale, self.scale)
    }
    fn line(&mut self, points: &[Point], color: Rgb, alpha: u8, width: f32) {
        let mut b = PathBuilder::new();
        b.move_to(points[0][0], points[0][1]);
        for &[x, y] in &points[1..] {
            b.line_to(x, y)
        }
        if let Some(path) = b.finish() {
            self.image.stroke_path(
                &path,
                &paint(color, alpha),
                &Stroke {
                    width,
                    line_cap: LineCap::Round,
                    ..Default::default()
                },
                self.transform(),
                None,
            )
        }
    }
    fn rounded(
        &mut self,
        r: HitRect,
        radius: f32,
        color: Rgb,
        alpha: u8,
        border: Option<(Rgb, u8, f32)>,
    ) {
        let inset = border.map_or(0., |b| b.2 / 2.);
        let (x, y, right, bottom) = (
            r.x + inset,
            r.y + inset,
            r.x + r.width - inset,
            r.y + r.height - inset,
        );
        let d = (radius.min(r.width / 2.).min(r.height / 2.) - inset).max(0.);
        let k = d * 0.5522848;
        let mut path = PathBuilder::new();
        path.move_to(x + d, y);
        path.line_to(right - d, y);
        path.cubic_to(right - d + k, y, right, y + d - k, right, y + d);
        path.line_to(right, bottom - d);
        path.cubic_to(
            right,
            bottom - d + k,
            right - d + k,
            bottom,
            right - d,
            bottom,
        );
        path.line_to(x + d, bottom);
        path.cubic_to(x + d - k, bottom, x, bottom - d + k, x, bottom - d);
        path.line_to(x, y + d);
        path.cubic_to(x, y + d - k, x + d - k, y, x + d, y);
        path.close();
        if let Some(path) = path.finish() {
            if alpha > 0 {
                self.image.fill_path(
                    &path,
                    &paint(color, alpha),
                    FillRule::Winding,
                    self.transform(),
                    None,
                )
            }
            if let Some((rgb, a, width)) = border {
                self.image.stroke_path(
                    &path,
                    &paint(rgb, a),
                    &Stroke {
                        width,
                        ..Default::default()
                    },
                    self.transform(),
                    None,
                )
            }
        }
    }
    fn glass(&mut self, r: HitRect) {
        self.rounded(r, 23., GLASS, 255, Some(([124, 150, 138], 255, 1.)))
    }
    fn text(&mut self, s: &str, mut x: f32, cy: f32, px: f32, rgb: Rgb) {
        let scale = self.scale;
        for c in s.chars() {
            let (m, mask) = self.font.0.rasterize(c, px * scale);
            let left = (x * scale).round() as i32 + m.xmin;
            let top = ((cy + px * 0.36) * scale).round() as i32 - m.ymin - m.height as i32;
            let stride = self.image.width() as usize;
            for (i, a) in mask.into_iter().enumerate() {
                if a == 0 {
                    continue;
                }
                let col = left + (i % m.width) as i32;
                let row = top + (i / m.width) as i32;
                if col < 0 || row < 0 || col as usize >= stride || row >= self.image.height() as i32
                {
                    continue;
                }
                let start = (row as usize * stride + col as usize) * 4;
                let dst = &mut self.image.data_mut()[start..start + 4];
                for j in 0..3 {
                    dst[j] = ((rgb[j] as u32 * a as u32 + dst[j] as u32 * (255 - a as u32) + 127)
                        / 255) as u8
                }
                dst[3] = a + ((dst[3] as u16 * (255 - a as u16) + 127) / 255) as u8;
            }
            x += self.font.advance(c, px);
        }
    }
    fn toast(&mut self, h: &HudState, pill: HitRect) -> Option<HitRect> {
        let heard = if h.show_heard || h.control.heard.is_empty() {
            String::new()
        } else {
            format!("“{}”", h.control.heard)
        };
        let width = (self
            .font
            .width(&heard, 13.)
            .max(self.font.width(&h.control.reply, 14.))
            + 32.)
            .clamp(64., MAX_REPLY_WIDTH)
            .min(h.width - 16.)
            .max(1.);
        let lines = self.font.reply_lines(&h.control.reply, width);
        let header = if heard.is_empty() { 0. } else { 21. };
        let height = (24. + header + 17. * lines.len() as f32).max(46.);
        let rect = if h.show_heard && (h.pill_visible() || h.busy()) {
            h.heard_rect(pill, width, height, None)?
        } else {
            HitRect {
                x: (pill.x + (pill.width - width) / 2.)
                    .min(h.width - width - 8.)
                    .max(8.),
                y: (pill.y + pill.height - height).max(8.),
                width,
                height,
            }
        };
        let HitRect { x, y, .. } = rect;
        self.glass(rect);
        if !heard.is_empty() {
            self.text(
                &self.font.lines(&heard, 13., width - 32., 1)[0],
                x + 16.,
                y + 20.,
                13.,
                [171, 195, 183],
            )
        }
        for (i, line) in lines.iter().enumerate() {
            self.text(line, x + 16., y + header + 20.5 + i as f32 * 17., 14., TEXT)
        }
        Some(rect)
    }
    fn heard_layout(
        &self,
        h: &HudState,
        pill: HitRect,
        reply: Option<HitRect>,
    ) -> Option<(HitRect, Vec<String>)> {
        let heard = h.heard()?;
        let natural_width = self.font.width(heard, 14.) + 32.;
        // Try every full-text layout before shortening; never scroll a moving overlay.
        for limit in [usize::MAX, 5, 4, 3, 2, 1] {
            for preferred in [340., 260., 180.] {
                let width = natural_width.clamp(64., preferred).min(h.width - 16.);
                if width <= 32. {
                    continue;
                }
                let lines = self.font.lines(heard, 14., width - 32., limit);
                let height = 44. + lines.len() as f32 * 18.;
                if let Some(rect) = h.heard_rect(pill, width, height, reply) {
                    return Some((rect, lines));
                }
            }
        }
        None
    }
    fn heard(&mut self, h: &HudState, pill: HitRect, reply: Option<HitRect>) {
        let Some((rect, lines)) = self.heard_layout(h, pill, reply) else {
            return;
        };
        self.glass(rect);
        self.text("Heard", rect.x + 16., rect.y + 18., 12., [171, 195, 183]);
        for (i, line) in lines.iter().enumerate() {
            self.text(line, rect.x + 16., rect.y + 40. + i as f32 * 18., 14., TEXT);
        }
    }
    fn widgets(&mut self, h: &HudState, accent: Rgb) -> InputRegions {
        let label = h.activity();
        let pill = h.pill(self.font.width(label, 14.));
        let regions = h.input_regions(pill);
        if h.pill_visible() {
            self.glass(pill);
            let cy = pill.y + 23.;
            let room = pill.width
                - if h.busy() { 72. } else { 32. }
                - if h.recording() { 37. } else { 0. };
            let label = &self.font.lines(label, 14., room + 0.01, 1)[0];
            self.text(label, pill.x + 16., cy, 14., TEXT);
            if h.recording() {
                for (i, amp) in [7., 13., 17., 10., 6.].into_iter().enumerate() {
                    let height = 4. + h.level * amp;
                    self.rounded(
                        HitRect {
                            x: pill.x + 26. + room + i as f32 * 6.,
                            y: cy - height / 2.,
                            width: 3.,
                            height,
                        },
                        1.5,
                        accent,
                        255,
                        None,
                    );
                }
            }
        }
        if let Some(stop) = regions.stop {
            let r = stop.0;
            let hover = h.stop_hover && !h.still();
            let (bg, a, fg) = if hover {
                (ALERT, 255, GLASS)
            } else {
                ([255; 3], 34, TEXT)
            };
            self.rounded(r, 18., bg, a, Some(([255; 3], 68, 1.)));
            self.text(
                "Stop",
                r.x + 18. - self.font.width("Stop", 12.) / 2.,
                r.y + 18.,
                12.,
                fg,
            )
        }
        let reply = if h.toast_visible() {
            self.toast(h, pill)
        } else {
            None
        };
        self.heard(h, pill, reply);
        regions
    }
    fn effects(&mut self, h: &HudState, accent: Rgb, tint: Rgb) {
        if h.controlling() {
            self.rounded(
                HitRect {
                    x: 0.,
                    y: 0.,
                    width: h.width,
                    height: h.height,
                },
                0.,
                tint,
                0,
                Some((tint, 84, 1.)),
            )
        }
        if h.gliding() {
            for (i, pair) in h.trail.windows(2).enumerate() {
                let t = (15 - h.trail.len() + i) as f32 / 13.;
                self.line(pair, accent, (t * t * 0.9 * 255.) as u8, 2.5 * t)
            }
            if let Some([a, b]) = h.arrow() {
                let (s, c) = (b[1] - a[1]).atan2(b[0] - a[0]).sin_cos();
                let wing = |y: f32| [b[0] - 10. * c - y * s, b[1] - 10. * s + y * c];
                self.line(&[a, b, wing(-6.)], accent, 255, 1.5);
                self.line(&[b, wing(6.)], accent, 255, 1.5)
            }
        }
        if let Some(([x, y], scale, opacity)) = h.ripple() {
            let r = 25. * scale;
            self.rounded(
                HitRect {
                    x: x - r,
                    y: y - r,
                    width: r * 2.,
                    height: r * 2.,
                },
                r,
                accent,
                0,
                Some((accent, (255. * opacity) as u8, 2. * scale)),
            )
        }
    }
}
/// The official wordmark outlines in premultiplied RGBA, at the height that fits `width`.
pub fn wordmark(width: usize) -> (Vec<u8>, [usize; 2]) {
    let svg = include_str!("../../../assets/brand/wordmark-dark.svg");
    let attr = |name| svg.split(name).nth(1).and_then(|s| s.split('"').next());
    let size = |name| attr(name).and_then(|s| s.parse::<f32>().ok());
    let (w, h) = size(" width=\"").zip(size(" height=\"")).expect("size");
    let scale = width as f32 / w;
    let height = (h * scale).ceil() as usize;
    let mut path = PathBuilder::new();
    let mut at = [0.; 2];
    let mut data = attr(" d=\"").expect("outlines");
    // The file only uses absolute M, L, H, V, Q and Z.
    while let Some(command) = data.chars().next() {
        let rest = &data[1..];
        let end = rest.find(|c: char| c.is_ascii_alphabetic());
        let (args, next) = rest.split_at(end.unwrap_or(rest.len()));
        data = next;
        let n: Vec<f32> = args.split(' ').filter_map(|v| v.parse().ok()).collect();
        match command {
            'M' => path.move_to(n[0], n[1]),
            'L' => n
                .as_chunks()
                .0
                .iter()
                .for_each(|&[x, y]| path.line_to(x, y)),
            'H' => path.line_to(n[0], at[1]),
            'V' => path.line_to(at[0], n[0]),
            'Q' => (n.as_chunks().0.iter()).for_each(|&[a, b, x, y]| path.quad_to(a, b, x, y)),
            _ => path.close(),
        }
        if let Some(p) = path.last_point() {
            at = [p.x, p.y]
        }
    }
    let mut image = Pixmap::new(width as u32, height as u32).expect("wordmark size");
    image.fill_path(
        &path.finish().expect("outlines"),
        &paint(TEXT, 255),
        FillRule::Winding,
        Transform::from_scale(scale, scale),
        None,
    );
    (image.take(), [width, height])
}
pub struct HudCompositor {
    pub renderer: AvatarRenderer,
    font: Typeface,
}
impl HudCompositor {
    pub async fn new() -> Self {
        Self::with_renderer(AvatarRenderer::new().await)
    }
    pub fn software() -> Self {
        Self::with_renderer(AvatarRenderer::software())
    }
    pub fn with_renderer(renderer: AvatarRenderer) -> Self {
        Self {
            renderer,
            font: Typeface::system(),
        }
    }
    /// Physical buffer dimensions. HudState and returned regions use logical coordinates.
    pub fn render_to_argb8888(
        &mut self,
        h: &HudState,
        width: u32,
        height: u32,
        scale: f32,
    ) -> (Vec<u8>, InputRegions) {
        let Some(image) = Pixmap::new(width, height) else {
            return (vec![], Default::default());
        };
        if !h.shown() || !scale.is_finite() || scale <= 0. {
            return (image.take(), Default::default());
        }
        let mut canvas = Canvas {
            image,
            font: &self.font,
            scale,
        };
        let bands = shades(h.avatar.color);
        let tint = if bands[4][0] > 0.9 {
            std::array::from_fn(|i| (bands[3][i] * 255.).round() as u8)
        } else {
            h.avatar.color
        };
        let accent = if h.control.phase == "error" {
            ALERT
        } else {
            tint
        };
        canvas.effects(h, accent, tint);
        let n = (SIZE * scale).round().max(1.) as u32;
        let pixels = self.renderer.render(&h.avatar.uniforms(n));
        let sprite_rect = h.sprite();
        if let Some(sprite) = PixmapRef::from_bytes(pixels, n, n) {
            canvas.image.draw_pixmap(
                (sprite_rect.x * scale).round() as i32,
                (sprite_rect.y * scale).round() as i32,
                sprite,
                &Default::default(),
                Transform::identity(),
                None,
            )
        }
        let regions = canvas.widgets(h, accent);
        let mut bytes = canvas.image.take();
        for p in bytes.as_chunks_mut::<4>().0 {
            if p[3] != 0 {
                *p = u32::from_be_bytes([p[3], p[0], p[1], p[2]]).to_ne_bytes()
            }
        }
        (bytes, regions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avatar::{Avatar, Direction, MINT, Motion, Pose, Side, TIP};
    use wisp_protocol::ControlState;

    struct SpriteMetrics {
        min_x: usize,
        min_y: usize,
        max_x: usize,
        max_y: usize,
        tip_err: Option<f32>,
    }

    /// Measure non-transparent sprite bounds and fingertip error (in logical pixels).
    /// Excludes the pale outer sticker rim (`alpha >= 200 && r < 160` for `MINT`) and
    /// averages the furthest 0.5-logical-pixel slice along the pointing axis.
    fn sprite_metrics(pixels: &[u8], size: usize, side: Side) -> SpriteMetrics {
        let mut min_x = size;
        let mut min_y = size;
        let mut max_x = 0;
        let mut max_y = 0;
        let scale = size as f32 / SIZE;
        let [tu, tv] = side.tip();
        let [dx, dy_up] = side.dir();
        let tip_x = tu * size as f32;
        let tip_y = tv * size as f32;
        let px_dir = [dx, -dy_up];
        let px_perp = [-px_dir[1], px_dir[0]];
        let mut tip_pts = Vec::new();
        for y in 0..size {
            for x in 0..size {
                let idx = (y * size + x) * 4;
                let a = pixels[idx + 3];
                if a > 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
                if a >= 200 && pixels[idx] < 160 {
                    let cx = x as f32 + 0.5;
                    let cy = y as f32 + 0.5;
                    let rx = cx - tip_x;
                    let ry = cy - tip_y;
                    if (rx * px_perp[0] + ry * px_perp[1]).abs() <= 6. * scale {
                        tip_pts.push((rx * px_dir[0] + ry * px_dir[1], cx, cy));
                    }
                }
            }
        }
        let max_proj = tip_pts
            .iter()
            .map(|p| p.0)
            .fold(f32::NEG_INFINITY, f32::max);
        let (mut sx, mut sy, mut n) = (0., 0., 0.);
        for &(proj, cx, cy) in &tip_pts {
            if proj >= max_proj - 0.5 * scale {
                sx += cx;
                sy += cy;
                n += 1.;
            }
        }
        let tip_err = (n > 0.).then(|| (sx / n - tip_x).hypot(sy / n - tip_y) / scale);
        SpriteMetrics {
            min_x,
            min_y,
            max_x,
            max_y,
            tip_err,
        }
    }

    #[test]
    fn frozen_hold_recomputed_and_cached() {
        let mut avatar = Avatar::default();
        let mut cpu = CpuAvatarRenderer::default();
        let u = avatar.uniforms(104);
        let first = cpu.render(&u).to_vec();
        avatar.step(
            Motion {
                pose: Pose::Error,
                ..Default::default()
            },
            0.05,
        );
        avatar.step(
            Motion {
                pose: Pose::Listening,
                level: 1.,
                still: true,
                ..Default::default()
            },
            42.,
        );
        let frozen = avatar.uniforms(104);
        assert_eq!(u, frozen);
        assert_eq!(first, cpu.render(&frozen));
        assert_eq!(first, CpuAvatarRenderer::default().render(&frozen));
    }
    #[test]
    fn silhouette_goldens() {
        let mut cpu = CpuAvatarRenderer::default();
        let mut avatar = Avatar::default();
        let mut fingerprints = std::collections::HashSet::new();
        for (pose, rgb, size, golden) in [
            (Pose::Hold, MINT, 104, [224890, 460429, 382350, 656144]),
            (
                Pose::Hold,
                [17, 34, 51],
                104,
                [208667, 242034, 265319, 656144],
            ),
            (Pose::Hold, [245; 3], 104, [496215, 504051, 500731, 656144]),
            (Pose::Hold, MINT, 208, [927127, 1872217, 1558732, 2667457]),
            (Pose::Listening, MINT, 104, [218890, 453027, 377553, 678239]),
            (Pose::Press, MINT, 104, [233307, 474450, 394373, 673126]),
            (Pose::Done, MINT, 104, [231806, 475146, 394598, 657406]),
            (Pose::Error, MINT, 104, [235507, 473438, 392365, 648141]),
        ] {
            avatar.color = rgb;
            avatar.settle(Motion {
                pose,
                level: 0.5,
                pointing: pose == Pose::Press,
                ..Default::default()
            });
            let bytes = cpu.render(&avatar.uniforms(size));
            let n = size as usize;
            let (pixels, rest) = bytes.as_chunks::<4>();
            assert!(rest.is_empty());
            assert_eq!(pixels.len(), n * n);
            for i in [0, n - 1, n * (n - 1), n * n - 1] {
                assert_eq!(pixels[i], [0; 4])
            }
            assert!(pixels.iter().all(|p| p[..3].iter().all(|c| *c <= p[3])));
            let center = pixels[n * (n / 2) + n / 2];
            assert_eq!(center[3], 255);
            let sums: [u64; 4] = std::array::from_fn(|i| pixels.iter().map(|p| p[i] as u64).sum());
            // Allow a few supersamples to cross a cel boundary on different libm implementations.
            for (actual, expected) in sums.into_iter().zip(golden) {
                assert!(actual.abs_diff(expected) <= 512, "{pose:?}: {sums:?}");
            }
            assert!(fingerprints.insert(sums));
        }
    }
    #[test]
    fn skipping_empty_space_keeps_the_picture() {
        let mut avatar = Avatar::default();
        for (pose, size) in [
            (Pose::Hold, 104),
            (Pose::Press, 104),
            (Pose::Fly, 104),
            (Pose::Dragged, 131),
        ] {
            avatar.settle(Motion {
                pose,
                pointing: pose == Pose::Press,
                ..Default::default()
            });
            let u = avatar.uniforms(size);
            let scene = Scene::new(&u);
            let n = size as usize;
            let fast = CpuAvatarRenderer::default().render(&u).to_vec();
            let full: Vec<u8> = (0..n * n).flat_map(|i| scene.pixel(i % n, i / n)).collect();
            assert!(fast == full, "{pose:?}");
            let skipped = (0..n / TILE * (n / TILE))
                .filter(|i| scene.empty(i % (n / TILE) * TILE, i / (n / TILE) * TILE))
                .count();
            assert!(skipped * 4 > (n / TILE).pow(2), "{pose:?}: {skipped}");
        }
    }
    #[test]
    fn wordmark_fits_its_width() {
        for width in [76, 152] {
            let (pixels, [w, h]) = wordmark(width);
            assert_eq!((w, h), (width, (width as f32 * 76. / 145.).ceil() as usize));
            let filled = |x: usize| (0..h).any(|y| pixels[(y * w + x) * 4 + 3] == 255);
            assert!(filled(w / 8) && filled(w * 7 / 8));
            assert_eq!(pixels[..4], [0; 4]);
        }
    }
    #[test]
    fn transparent_frozen_canvas() {
        let mut h = HudState::new(640, 480);
        let mut c = HudCompositor::software();
        let (hidden, regions) = c.render_to_argb8888(&h, 640, 480, 1.);
        assert_eq!(regions, InputRegions::default());
        assert!(hidden.iter().all(|&x| x == 0));
        h.update(ControlState {
            phase: "observing".into(),
            active: true,
            freeze_epoch: 5,
            ..ControlState::idle(7)
        });
        let (a, input) = c.render_to_argb8888(&h, 640, 480, 1.);
        let stop = input.stop.unwrap().0;
        let pixel = |x: usize, y: usize| {
            u32::from_ne_bytes(a[(y * 640 + x) * 4..][..4].try_into().unwrap())
        };
        assert_eq!(pixel(100, 100), 0);
        assert_eq!(pixel(stop.x as usize + 18, stop.y as usize + 18) >> 24, 255);
        assert_eq!(pixel(0, 100) >> 24, 84);
        h.stop_hover = true;
        h.tick(12.);
        assert_eq!((a, input), c.render_to_argb8888(&h, 640, 480, 1.));
    }
    #[test]
    fn scaled_stop_meter_and_grip() {
        let mut h = HudState::new(400, 300);
        h.settle([500., 500.]);
        h.reduced_motion = true;
        let mut c = HudCompositor {
            renderer: AvatarRenderer::software(),
            font: Typeface::bundled(),
        };
        h.update(ControlState::idle(1));
        let (frame, input) = c.render_to_argb8888(&h, 800, 600, 2.);
        let pixel = |frame: &[u8], x: f32, y: f32| {
            let index = ((y * 2.) as usize * 800 + (x * 2.) as usize) * 4;
            u32::from_ne_bytes(frame[index..index + 4].try_into().unwrap())
        };
        let grip = input.grip.unwrap().0;
        assert_eq!(
            pixel(&frame, grip.x + grip.width / 2., grip.y + grip.height / 2.) >> 24,
            255
        );
        h.update(ControlState {
            phase: "listening".into(),
            level: 1.,
            ..ControlState::idle(2)
        });
        h.tick(0.085);
        h.stop_hover = true;
        let (frame, input) = c.render_to_argb8888(&h, 800, 600, 2.);
        let stop = input.stop.unwrap().0;
        assert!(input.grip.is_none());
        assert_eq!(pixel(&frame, stop.x + 18., stop.y + 8.), 0xffffa09a);
        let pill = h.pill(c.font.width("Listening", 14.));
        for i in 0..5 {
            let x = pill.x + 27.5 + c.font.width("Listening", 14.) + i as f32 * 6.;
            assert_eq!(pixel(&frame, x, pill.y + 23.), 0xff6ce5b5);
        }
    }
    #[test]
    fn close_pill_fits_label_and_stays_clear_at_screen_edges() {
        let font = Typeface::bundled();
        let mut h = HudState::new(800, 600);
        h.update(ControlState::idle(1));
        h.toggle_menu();
        assert_eq!(h.activity(), "Close mascot");
        let label = "Close mascot";
        let width = font.width(label, 14.);
        for [x, y] in [[8., 8.], [730., 8.], [8., 530.], [730., 530.]] {
            h.settle([x * 1000. / 800., y * 1000. / 600.]);
            let pill = h.pill(width);
            assert_eq!(font.lines(label, 14., pill.width - 32. + 0.01, 1), [label]);
            assert!(pill.x >= 0. && pill.x + pill.width <= h.width);
            assert!(pill.y >= 0. && pill.y + pill.height <= h.height);
            let [_, tip_y] = h.tip();
            assert!(
                pill.y + pill.height <= tip_y - SIZE * TIP[1]
                    || pill.y >= tip_y + SIZE * (1. - TIP[1])
            );
            assert_eq!(h.input_regions(pill).close.unwrap().0, pill);
        }
    }

    #[test]
    fn heard_off_preserves_frames_and_on_removes_only_the_reply_transcript() {
        let mut h = HudState::new(800, 600);
        h.reduced_motion = true;
        h.update(ControlState {
            phase: "thinking".into(),
            heard: "open downloads".into(),
            active: true,
            ..ControlState::idle(1)
        });
        let mut renderer = HudCompositor::software();
        let original = renderer.render_to_argb8888(&h, 800, 600, 1.);
        h.control.heard.clear();
        assert_eq!(original, renderer.render_to_argb8888(&h, 800, 600, 1.));
        h.update(ControlState {
            phase: "done".into(),
            heard: "open downloads".into(),
            reply: "Opened downloads".into(),
            ..ControlState::idle(2)
        });
        h.tick(0.6);
        let font = Typeface::bundled();
        let toast = |h: &HudState| {
            let mut canvas = Canvas {
                image: Pixmap::new(800, 600).unwrap(),
                font: &font,
                scale: 1.,
            };
            assert!(canvas.toast(h, h.pill(90.)).is_some());
            canvas.image.take()
        };
        let legacy = toast(&h);
        h.control.heard.clear();
        assert_ne!(legacy, toast(&h), "Off must keep the legacy reply header");
        h.show_heard = true;
        let separate = toast(&h);
        h.control.heard = "open downloads".into();
        assert_eq!(
            separate,
            toast(&h),
            "On must never duplicate the transcript in the reply"
        );
    }

    #[test]
    fn full_transcript_wraps_at_all_screen_edges_and_leaves_reply_and_stop_clear() {
        let font = Typeface::bundled();
        let heard: String = "Open the downloads folder and find the latest document, then move it into the project folder without changing its name."
            .chars().take(120).collect();
        for [width, height] in [[1366, 768], [800, 600]] {
            let mut canvas = Canvas {
                image: Pixmap::new(width, height).unwrap(),
                font: &font,
                scale: 1.,
            };
            let mut h = HudState::new(width, height);
            h.reduced_motion = true;
            h.show_heard = true;
            for home in [
                [0., 0.],
                [500., 0.],
                [1000., 0.],
                [0., 500.],
                [1000., 500.],
                [0., 1000.],
                [500., 1000.],
                [1000., 1000.],
            ] {
                h.settle(home);
                for phase in ["thinking", "acting", "done"] {
                    h.update(ControlState {
                        phase: phase.into(),
                        active: phase != "done",
                        action: if phase == "acting" {
                            "Click".into()
                        } else {
                            String::new()
                        },
                        points: if phase == "acting" {
                            vec![home.map(|v| v as u32)]
                        } else {
                            Vec::new()
                        },
                        heard: heard.clone(),
                        reply: if phase == "done" {
                            "Opened the folder and moved the document.".repeat(3)
                        } else {
                            String::new()
                        },
                        ..ControlState::idle(h.control.seq + 1)
                    });
                    h.tick(0.6);
                    let pill = h.pill(font.width(h.activity(), 14.));
                    let reply = if h.toast_visible() {
                        canvas.toast(&h, pill)
                    } else {
                        None
                    };
                    let (rect, lines) = canvas.heard_layout(&h, pill, reply).unwrap();
                    assert!(lines.len() > 1 && lines.iter().all(|s| !s.contains('…')));
                    assert_eq!(
                        lines
                            .concat()
                            .chars()
                            .filter(|c| !c.is_whitespace())
                            .collect::<String>(),
                        heard
                            .chars()
                            .filter(|c| !c.is_whitespace())
                            .collect::<String>(),
                    );
                    assert!(
                        lines
                            .iter()
                            .all(|line| font.width(line, 14.) <= rect.width - 32. + 0.01)
                    );
                    assert!(rect.x >= 0. && rect.y >= 0.);
                    assert!(rect.x + rect.width <= h.width && rect.y + rect.height <= h.height);
                    assert!(!rect.overlaps(pill));
                    assert!(reply.is_none_or(|reply| !rect.overlaps(reply)));
                    let input = h.input_regions(pill);
                    assert!(!rect.overlaps(h.sprite()));
                    assert!(input.stop.is_none_or(|stop| !rect.overlaps(stop.0)));
                    assert!(input.grip.is_none_or(|grip| !rect.overlaps(grip.0)));
                    assert!(input.close.is_none_or(|close| !rect.overlaps(close.0)));
                    if phase == "acting" {
                        assert!(!rect.overlaps(HitRect {
                            x: home[0] * h.width / 1000. - 24.,
                            y: home[1] * h.height / 1000. - 24.,
                            width: 48.,
                            height: 48.,
                        }));
                    }
                    let actual = canvas.widgets(&h, MINT);
                    assert_eq!(input, actual, "The transcript must not add an input region");
                }
                // Start a fresh voice turn so the previous timer cannot affect the next home.
                h.update(ControlState {
                    phase: "listening".into(),
                    ..ControlState::idle(h.control.seq + 1)
                });
            }
        }
    }

    #[test]
    fn heard_shortens_only_when_full_text_cannot_fit_and_hides_without_space() {
        let font = Typeface::bundled();
        let mut h = HudState::new(220, 220);
        h.show_heard = true;
        h.update(ControlState {
            phase: "thinking".into(),
            heard: "W".repeat(120),
            ..ControlState::idle(1)
        });
        let canvas = Canvas {
            image: Pixmap::new(220, 220).unwrap(),
            font: &font,
            scale: 1.,
        };
        let pill = HitRect {
            x: 8.,
            y: 150.,
            width: 204.,
            height: 46.,
        };
        let (rect, lines) = canvas.heard_layout(&h, pill, None).unwrap();
        assert!(lines.last().unwrap().ends_with('…'));
        assert!(!rect.overlaps(pill));
        let screen = HitRect {
            x: 0.,
            y: 0.,
            width: 220.,
            height: 220.,
        };
        assert!(canvas.heard_layout(&h, pill, Some(screen)).is_none());
    }

    #[test]
    fn frozen_captures_are_identical_with_heard_on_or_off_even_after_timeout() {
        let mut off = HudState::new(800, 600);
        let mut on = HudState::new(800, 600);
        off.reduced_motion = true;
        on.reduced_motion = true;
        on.show_heard = true;
        let mut compositor = HudCompositor::software();
        let mut frames = |off: &HudState, on: &HudState| {
            (
                compositor.render_to_argb8888(off, 800, 600, 1.),
                compositor.render_to_argb8888(on, 800, 600, 1.),
            )
        };
        let spoken = ControlState {
            phase: "thinking".into(),
            active: true,
            heard: "Open downloads and move the newest document into the project folder".into(),
            ..ControlState::idle(1)
        };
        off.update(spoken.clone());
        on.update(spoken.clone());
        let (a, b) = frames(&off, &on);
        assert_ne!(a.0, b.0, "The transcript is visible before any action");
        assert_eq!(a.1, b.1, "Clicks must pass through the transcript");
        for seq in [2, 4] {
            let capture = ControlState {
                seq,
                phase: "observing".into(),
                freeze_epoch: seq,
                ..spoken.clone()
            };
            off.update(capture.clone());
            on.update(capture);
            let (a, b) = frames(&off, &on);
            assert_eq!(
                a, b,
                "Neither capture nor visual-change detection may see the bubble"
            );
            off.tick(20.);
            on.tick(20.);
            let (later_off, later_on) = frames(&off, &on);
            assert_eq!(a, later_off);
            assert_eq!(
                b, later_on,
                "The frozen bytes must not change at the transcript deadline"
            );
            off.update(ControlState {
                seq: seq + 1,
                ..spoken.clone()
            });
            on.update(ControlState {
                seq: seq + 1,
                ..spoken.clone()
            });
            assert!(
                on.heard().is_some(),
                "Hidden capture time must not consume reading time"
            );
        }
        off.tick(20.);
        on.tick(20.);
        assert_eq!(on.heard(), None);
        let (a, b) = frames(&off, &on);
        assert_eq!(
            a, b,
            "Expiry restores the original HUD without changing any input region"
        );
    }

    #[test]
    fn safety_replies_fit_the_mascot_bubble() {
        let font = Typeface::bundled();
        for message in wisp_protocol::safe_message::SafeMessage::ALL {
            let reply = format!("Error: {message}");
            let lines = font.reply_lines(&reply, MAX_REPLY_WIDTH);
            assert!(lines.len() <= 5);
            assert!(lines.iter().all(|line| font.width(line, 14.) <= 308.));
            assert_eq!(
                lines
                    .iter()
                    .flat_map(|line| line.split_whitespace())
                    .collect::<Vec<_>>()
                    .join(" "),
                reply
            );
        }
    }

    #[test]
    fn bundled_text_and_toast() {
        let font = Typeface::bundled();
        let mut c = Canvas {
            image: Pixmap::new(640, 480).unwrap(),
            font: &font,
            scale: 1.,
        };
        let mut h = HudState::new(640, 480);
        h.update(ControlState {
            phase: "done".into(),
            reply: "This is a long reply for testing the wrapped message.".repeat(8),
            heard: "test".into(),
            ..ControlState::idle(1)
        });
        h.tick(0.2);
        assert!(h.toast_visible());
        let lines = font.lines(&h.control.reply, 14., 308., 5);
        assert_eq!(lines.len(), 5);
        assert!(lines[4].ends_with('…'));
        c.widgets(&h, MINT);
        assert!(
            c.image
                .data()
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[..3].iter().zip(TEXT).all(|(a, b)| a.abs_diff(b) < 48))
        );
        h.tick(5.5);
        assert!(!h.toast_visible());
        assert!(h.idle());
    }
    #[test]
    fn fingertip_within_one_pixel_on_every_side_and_scale() {
        let mut cpu = CpuAvatarRenderer::default();
        let mut avatar = Avatar::default();
        for side in [
            Side::BottomRight,
            Side::BottomLeft,
            Side::TopRight,
            Side::TopLeft,
        ] {
            for (pose, strike) in [(Pose::Hold, 0.), (Pose::Press, 1.), (Pose::Drag, 0.)] {
                avatar.settle(Motion {
                    pose,
                    side,
                    pointing: true,
                    strike,
                    ..Default::default()
                });
                for size in [104u32, 208u32] {
                    let pixels = cpu.render(&avatar.uniforms(size));
                    let m = sprite_metrics(pixels, size as usize, side);
                    let err = m.tip_err.expect("fingertip pixels");
                    assert!(err <= 1.0, "{side:?} {pose:?} @{size}: tip_err={err:.2}px");
                    assert!(
                        m.min_x > 0
                            && m.min_y > 0
                            && m.max_x + 1 < size as usize
                            && m.max_y + 1 < size as usize,
                        "{side:?} {pose:?} @{size}: edge contact [{},{}..{},{}]",
                        m.min_x,
                        m.min_y,
                        m.max_x,
                        m.max_y
                    );
                }
            }
        }
    }
    #[test]
    fn no_pixels_touch_box_edge_in_any_pose_or_turn() {
        use Pose::*;
        let mut cpu = CpuAvatarRenderer::default();
        let mut avatar = Avatar::default();
        let check = |cpu: &mut CpuAvatarRenderer, avatar: &Avatar, side: Side, label: &str| {
            let pixels = cpu.render(&avatar.uniforms(104));
            let m = sprite_metrics(pixels, 104, side);
            assert!(
                m.min_x < m.max_x
                    && m.min_y < m.max_y
                    && m.min_x > 0
                    && m.min_y > 0
                    && m.max_x < 103
                    && m.max_y < 103,
                "{label}: edge contact [{},{}..{},{}]",
                m.min_x,
                m.min_y,
                m.max_x,
                m.max_y
            );
        };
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
            let pointing = matches!(pose, Fly | Press | RightPress | Drag | Scroll);
            let sides: &[Side] = if pointing {
                &[
                    Side::BottomRight,
                    Side::BottomLeft,
                    Side::TopRight,
                    Side::TopLeft,
                ]
            } else {
                &[Side::BottomRight]
            };
            for &side in sides {
                avatar.settle(Motion {
                    pose,
                    side,
                    pointing,
                    level: 1.,
                    strike: if pose == Press { 1. } else { 0. },
                    drag_x: -1.,
                    drag_y: 1.,
                    ..Default::default()
                });
                check(&mut cpu, &avatar, side, &format!("{pose:?} {side:?}"));
            }
        }
        // Fast turns between sides across flight directions, including the North -> BottomLeft wrap.
        for (from, to, fly_dir) in [
            (Side::BottomRight, Side::BottomLeft, Direction::E),
            (Side::BottomRight, Side::BottomLeft, Direction::N),
            (Side::BottomLeft, Side::BottomRight, Direction::W),
            (Side::BottomRight, Side::TopRight, Direction::S),
            (Side::TopRight, Side::TopLeft, Direction::E),
            (Side::BottomLeft, Side::TopRight, Direction::NW),
        ] {
            avatar.settle(Motion {
                pose: Press,
                side: from,
                pointing: true,
                ..Default::default()
            });
            for step in 1..=7 {
                let t = step as f32 * 0.032;
                for _ in 0..2 {
                    avatar.step(
                        Motion {
                            pose: if t < 0.18 { Fly } else { Press },
                            direction: if t < 0.09 { fly_dir } else { Direction::Rest },
                            side: to,
                            pointing: true,
                            strike: if (0.18..0.24).contains(&t) { 1. } else { 0. },
                            ..Default::default()
                        },
                        0.016,
                    );
                }
                check(
                    &mut cpu,
                    &avatar,
                    to,
                    &format!("turn {from:?}->{to:?} {fly_dir:?} step {step}"),
                );
            }
        }
    }
    #[test]
    fn rendered_right_edge_and_freeze_keep_side_and_accuracy() {
        let mut comp = HudCompositor {
            renderer: AvatarRenderer::software(),
            font: Typeface::bundled(),
        };
        let mut h = HudState::new(1366, 768);
        h.reduced_motion = false;
        h.gnome = false;
        h.update(ControlState::idle(0));
        // Fly North from default rest to the right edge; arrives facing right on BottomLeft.
        h.update(ControlState {
            phase: "acting".into(),
            active: true,
            action: "Click".into(),
            points: vec![[1000, 500]],
            ..ControlState::idle(1)
        });
        for _ in 0..14 {
            h.tick(0.016);
        }
        assert_eq!(h.side(), Side::BottomLeft);
        let u = h.avatar.uniforms(104);
        assert!(u.params[0] > 0.2, "should face right, yaw={}", u.params[0]);
        let pixels = comp.renderer.render(&u);
        let m = sprite_metrics(pixels, 104, Side::BottomLeft);
        let err = m.tip_err.expect("fingertip pixels");
        assert!(err <= 1.0, "right-edge tip_err={err:.2}px");
        let s = h.sprite();
        assert!(s.x + m.min_x as f32 >= 0.);
        assert!(s.x + m.max_x as f32 <= h.width + 1.5);

        // Freeze on BottomLeft holds the exact same frame across ticks and hover changes.
        h.update(ControlState {
            phase: "observing".into(),
            active: true,
            freeze_epoch: 11,
            ..ControlState::idle(2)
        });
        assert_eq!(h.side(), Side::BottomLeft);
        let frozen = comp.render_to_argb8888(&h, 1366, 768, 1.);
        h.stop_hover = true;
        h.tick(15.);
        assert_eq!(h.side(), Side::BottomLeft);
        assert_eq!(frozen, comp.render_to_argb8888(&h, 1366, 768, 1.));
    }
}

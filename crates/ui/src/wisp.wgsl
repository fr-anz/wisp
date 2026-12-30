struct AvatarUniforms {
    params: vec4f,
    body: vec4f,
    motion: vec4f,
    handA: vec4f,
    handB: vec4f,
    eyes: vec4f,
    eyeRatio: vec4f,
    tip: vec4f,
    lit: vec4f,
    mid: vec4f,
    shade: vec4f,
    shine: vec4f,
    ink: vec4f,
    rim: vec4f,
}
@group(0) @binding(0) var<uniform> u: AvatarUniforms;
const FOV: f32 = 0.3333;                      // tan(half the view), with headroom for tails in motion
const EYE: vec3f = vec3f(0.0, 2.38, 3.85);
const HEART: vec3f = vec3f(0.0, 0.72, 0.0);

const RIGHT: vec3f = vec3f(1.0, 0.0, 0.0);

const LIGHT: vec3f = vec3f(-0.4575, 0.6691, 0.5856);

var<private> shift: vec3f;
var<private> centerA: vec3f;
var<private> centerB: vec3f;
var<private> fingerA: vec3f;
var<private> fingerB: vec3f;
var<private> azAngle: f32;
var<private> bzAngle: f32;
var<private> FWD: vec3f;
var<private> UP: vec3f;
var<private> tall: f32;
var<private> wide: f32;

fn rx(p: vec3f, a: f32) -> vec3f { var c = cos(a); var s = sin(a); return vec3f(p.x, c*p.y - s*p.z, s*p.y + c*p.z); }
fn ry(p: vec3f, a: f32) -> vec3f { var c = cos(a); var s = sin(a); return vec3f(c*p.x + s*p.z, p.y, -s*p.x + c*p.z); }
fn rz(p: vec3f, a: f32) -> vec3f { var c = cos(a); var s = sin(a); return vec3f(c*p.x - s*p.y, s*p.x + c*p.y, p.z); }
fn spin(p: vec3f, a: f32) -> vec3f { return p*cos(a) + cross(FWD, p)*sin(a) + FWD*dot(FWD, p)*(1.0 - cos(a)); }

fn toBody(point: vec3f) -> vec3f {
    var p = point;
    p = rx(ry(spin(p - HEART - shift, -u.body.w), -u.params.x), -u.body.z);
    return vec3f(p.x / wide, p.y / tall, p.z / wide) + HEART;
}
fn toWorld(point: vec3f) -> vec3f {
    var p = point;
    p = (p - HEART) * vec3f(wide, tall, wide);
    return spin(ry(rx(p, u.body.z), u.params.x), u.body.w) + HEART + shift;
}
fn setup() {
    tall = 1.0 + u.body.x;
    wide = 1.0 / sqrt(tall);
    var dirW = normalize(u.tip.z * RIGHT + u.tip.w * UP);
    var backW = -dirW;
    shift = vec3f(0.0, u.body.y, 0.0) + dirW * (1.41421356 * u.motion.y);
    var ndc = vec2f(u.tip.x * 2.0 - 1.0, 1.0 - u.tip.y * 2.0) * FOV;
    var tipW = EYE + 3.9 * (FWD + ndc.x * RIGHT + ndc.y * UP);
    var palmW = tipW + backW * 0.36;
    var pa = u.handA.w;
    var pb = u.handB.w;
    centerA = mix(toWorld(u.handA.xyz), palmW, pa);
    centerB = mix(toWorld(u.handB.xyz), palmW, pb);
    fingerA = mix(centerA, tipW + backW * 0.060, pa);
    fingerB = mix(centerB, tipW + backW * 0.060, pb);
    azAngle = mix(0.31, atan2(u.tip.w, -u.tip.z), pa);
    bzAngle = mix(-0.24 - u.body.w, atan2(-u.tip.w, u.tip.z), pb);
}

fn smin(a: f32, b: f32, k: f32) -> f32 { var h = max(k - abs(a - b), 0.0) / k; return min(a, b) - h*h*k*0.25; }
fn ellipsoid(p: vec3f, r: vec3f) -> f32 { var k = length(p / r); return k * (k - 1.0) / max(length(p / (r*r)), 1e-6); }
fn cone(p: vec3f, a: vec3f, b: vec3f, r1: f32, r2: f32) -> f32 {
    var ba = b - a; var pa = p - a;
    var l2 = dot(ba, ba); var rr = r1 - r2; var a2 = l2 - rr*rr; var il2 = 1.0 / l2;
    var y = dot(pa, ba); var z = y - l2;
    var v = pa*l2 - ba*y;
    var x2 = dot(v, v); var y2 = y*y*l2; var z2 = z*z*l2; var k = sign(rr)*rr*rr*x2;
    if (sign(z)*a2*z2 > k) { return sqrt(x2 + z2)*il2 - r2; }
    if (sign(y)*a2*y2 < k) { return sqrt(x2 + y2)*il2 - r1; }
    return (sqrt(max(x2*a2*il2, 0.0)) + y*rr)*il2 - r1;
}
fn tail(p: vec3f, a: vec3f, b: vec3f, r1: f32, r2: f32, bend: f32) -> f32 {
    var d = b - a;
    var len = length(d);
    d /= len;
    var s = clamp(dot(p - a, d) / len, 0.0, 1.3);
    return cone(p - bend*s*s*vec3f(0.0, -d.z, d.y), a, b, r1, r2);
}
fn mitten(p: vec3f) -> f32 {
    var d = smin(ellipsoid(p - vec3f(0.0, 0.038, 0.0), vec3f(0.138, 0.122, 0.124)),
                   ellipsoid(p - vec3f(-0.07, -0.06, 0.015), vec3f(0.072, 0.088, 0.080)), 0.044);
    return smin(d, ellipsoid(p - vec3f(0.07, -0.052, 0.015), vec3f(0.072, 0.086, 0.080)), 0.044);
}

fn bodyDistance(p: vec3f) -> f32 {
    var bend = u.motion.x;
    var d = ellipsoid(p - vec3f(0.0, 0.72, 0.10), vec3f(0.55, 0.52, 0.55));
    d = smin(d, tail(p, vec3f(0.0, 0.76, 0.04), vec3f(bend, 1.56, -0.68), 0.49, 0.020, 0.14), 0.14);
    return smin(d, tail(p, vec3f(0.12, 0.76, -0.10), vec3f(0.40 + bend*1.35, 1.36, -0.74), 0.25, 0.017, 0.09), 0.10) * 0.72;
}
// x is distance, y is 1 for the body and 2 for the loose parts.
fn map(w: vec3f) -> vec2f {
    var p = toBody(w);
    var b = bodyDistance(p);
    var loose = ellipsoid(rx(p - vec3f(0.40 + u.motion.x*0.6, 0.94, -0.70), -0.873), vec3f(0.060, 0.066, 0.225));
    loose *= 0.8;
    var pa = u.handA.w;
    var pb = u.handB.w;
    var a = mitten(rz(ry(w - centerA, -u.params.x * (1.0 - pa)), azAngle));
    if (pa > 0.02) {
        a = smin(a, cone(w, centerA, fingerA, 0.10, 0.026), 0.06);
    }
    var hb = mitten(rz(ry(w - centerB, -u.params.x * (1.0 - pb)), bzAngle));
    if (pb > 0.02) {
        hb = smin(hb, cone(w, centerB, fingerB, 0.10, 0.026), 0.06);
    }
    loose = min(loose, min(a, hb));
    return select(vec2f(loose, 2.0), vec2f(b, 1.0), b < loose);
}
fn normalAt(p: vec3f) -> vec3f {
    const e: vec2f = vec2f(1.0, -1.0) * 0.002;
    return normalize(e.xyy*map(p + e.xyy).x + e.yyx*map(p + e.yyx).x + e.yxy*map(p + e.yxy).x + e.xxx*map(p + e.xxx).x);
}

fn eye(point: vec2f, side: f32) -> f32 {
    var p = point;
    var r = u.eyes.xy * (select(u.eyeRatio.xy, vec2f(1.0), side > 0.0));
    p -= vec2f(side*0.205 + u.eyes.z, 0.83 + u.eyes.w);
    if (u.params.y > 2.5) {                       // > <
        p.x *= side;
        var q = vec2f(p.x + 0.055, abs(p.y));  // point faces the nose
        var e = vec2f(0.13, 0.115);
        return length(q - e*clamp(dot(q, e)/dot(e, e), 0.0, 1.0)) - 0.036;
    }
    if (u.params.y > 0.5) {
        var way = select(-1.0, 1.0, u.params.y < 1.5);
        p.y = p.y*way + 0.05;
        var arc = abs(length(p) - 0.105) - 0.036;
        return max(arc, -p.y - 0.005);
    }
    var d = (length(p / r) - 1.0) * min(r.x, r.y);
    if (abs(u.motion.w) > 0.01) { d = max(d, p.y - r.y*0.50 - p.x*side*u.motion.w); }
    return d;
}

fn sampleAt(uv: vec2f) -> vec4f {
    var q = vec2f(uv.x*2.0 - 1.0, 1.0 - uv.y*2.0) * FOV;
    var ray = normalize(FWD + q.x*RIGHT + q.y*UP);
    var t = 2.3; var nearest = 1e4f; var nearestT = 4.0; var id = 0.0;
    for (var i = 0; i < 56; i++) {
        var hit = map(EYE + ray*t);
        if (hit.x < nearest) { nearest = hit.x; nearestT = t; }
        if (hit.x < 0.003) { id = hit.y; break; }
        t += hit.x * 0.92;
        if (t > 6.2) { break; }
    }
    var px = 2.0*nearestT*FOV / u.params.z;
    if (id > 0.0) {
        var w = EYE + ray*t; var n = normalAt(w); var p = toBody(w);
        var light = dot(n, LIGHT);
        var c = select(select(u.shade.rgb, u.mid.rgb, light > -0.02), u.lit.rgb, light > 0.42);
        if (id < 1.5) {
            if (light > 0.42 && dot(n, normalize(LIGHT - ray)) > 0.988 && p.y > 0.95 && p.y < 1.25 && p.z > -0.2) { c = u.shine.rgb; }
            if (p.z > 0.25) { c = mix(u.ink.rgb, c, smoothstep(-px, px, min(eye(p.xy, 1.0), eye(p.xy, -1.0)))); }
        }
        return vec4f(c, 1.0);
    }
    // Double outline, about two logical pixels each at the default size.
    var dark = 0.022; var pale = 0.046;
    var a = 1.0 - smoothstep(pale - px, pale + px*0.5, nearest);
    var k = 1.0 - smoothstep(dark - px, dark + px, nearest);
    return vec4f(mix(u.rim.rgb, u.ink.rgb, k)*a, a);
}

@vertex fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4f {
    let corners = array(vec2f(-1., -1.),vec2f(3., -1.),vec2f(-1., 3.));
    return vec4f(corners[idx],0.,1.);
}

@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    FWD = normalize(vec3f(0.0, 0.84, -0.05) - EYE);
    UP = normalize(cross(RIGHT, FWD));
    let uv = pos.xy / u.params.z;
    setup();
    var px = vec2f(1.0 / u.params.z);
    return (sampleAt(uv + px*vec2f(-0.125, -0.375)) + sampleAt(uv + px*vec2f(0.375, -0.125))
               + sampleAt(uv + px*vec2f(-0.375, 0.125)) + sampleAt(uv + px*vec2f(0.125, 0.375)))
              * 0.25;
}

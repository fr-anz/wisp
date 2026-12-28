#version 440
// Wisp's body as a signed distance field, shaded in flat cel bands.
// WispAvatar.qml animates the uniforms. Rebuild wisp.frag.qsb with ui/build-shaders.sh.
layout(location = 0) in vec2 qt_TexCoord0;
layout(location = 0) out vec4 fragColor;
layout(std140, binding = 0) uniform buf {
    mat4 qt_Matrix;
    float qt_Opacity;
    float yaw;      // 0 faces the viewer, +pi/2 faces right
    float eyeMode;  // 0 oval, 1 smile, 2 closed, 3 pinched
    float pixels;   // physical pixels across the item
    vec4 body;      // squash, hover, pitch, screen-plane roll
    vec4 motion;    // tail bend, lunge towards the tip, pointing 0..1, brow slant
    vec4 handA;     // the pointing hand, in body space
    vec4 handB;
    vec4 eyes;      // width, height, gaze x, gaze y
    vec4 eyeRatio;  // size of the second eye relative to the first
    vec4 tip;       // pointing tip in item coordinates
    vec4 lit;
    vec4 mid;
    vec4 shade;
    vec4 shine;
    vec4 ink;       // eyes and inner outline
    vec4 rim;       // outer outline
};

const float FOV = 0.3333;                      // tan(half the view), with headroom for tails in motion
const vec3 EYE = vec3(0.0, 2.38, 3.85);
const vec3 HEART = vec3(0.0, 0.72, 0.0);
const vec3 FWD = normalize(vec3(0.0, 0.84, -0.05) - EYE);
const vec3 RIGHT = vec3(1.0, 0.0, 0.0);
const vec3 UP = normalize(cross(RIGHT, FWD));
const vec3 LIGHT = vec3(-0.4575, 0.6691, 0.5856);

vec3 shift, tipW, palmW, centerA, centerB;
float tall, wide;

vec3 rx(vec3 p, float a) { float c = cos(a), s = sin(a); return vec3(p.x, c*p.y - s*p.z, s*p.y + c*p.z); }
vec3 ry(vec3 p, float a) { float c = cos(a), s = sin(a); return vec3(c*p.x + s*p.z, p.y, -s*p.x + c*p.z); }
vec3 rz(vec3 p, float a) { float c = cos(a), s = sin(a); return vec3(c*p.x - s*p.y, s*p.x + c*p.y, p.z); }
vec3 spin(vec3 p, float a) { return p*cos(a) + cross(FWD, p)*sin(a) + FWD*dot(FWD, p)*(1.0 - cos(a)); }

vec3 toBody(vec3 p) {
    p = rx(ry(spin(p - HEART - shift, -body.w), -yaw), -body.z);
    return vec3(p.x / wide, p.y / tall, p.z / wide) + HEART;
}
vec3 toWorld(vec3 p) {
    p = (p - HEART) * vec3(wide, tall, wide);
    return spin(ry(rx(p, body.z), yaw), body.w) + HEART + shift;
}
void setup() {
    tall = 1.0 + body.x;
    wide = 1.0 / sqrt(tall);
    shift = vec3(0.0, body.y, 0.0) + (UP - RIGHT) * motion.y;
    vec2 ndc = vec2(tip.x * 2.0 - 1.0, 1.0 - tip.y * 2.0) * FOV;
    tipW = EYE + 3.9 * (FWD + ndc.x * RIGHT + ndc.y * UP);
    palmW = tipW + normalize(RIGHT - UP) * 0.36;
    centerA = mix(toWorld(handA.xyz), palmW, motion.z);
    centerB = toWorld(handB.xyz);
}

float smin(float a, float b, float k) { float h = max(k - abs(a - b), 0.0) / k; return min(a, b) - h*h*k*0.25; }
float ellipsoid(vec3 p, vec3 r) { float k = length(p / r); return k * (k - 1.0) / max(length(p / (r*r)), 1e-6); }
float cone(vec3 p, vec3 a, vec3 b, float r1, float r2) {
    vec3 ba = b - a, pa = p - a;
    float l2 = dot(ba, ba), rr = r1 - r2, a2 = l2 - rr*rr, il2 = 1.0 / l2;
    float y = dot(pa, ba), z = y - l2;
    vec3 v = pa*l2 - ba*y;
    float x2 = dot(v, v), y2 = y*y*l2, z2 = z*z*l2, k = sign(rr)*rr*rr*x2;
    if (sign(z)*a2*z2 > k) return sqrt(x2 + z2)*il2 - r2;
    if (sign(y)*a2*y2 < k) return sqrt(x2 + y2)*il2 - r1;
    return (sqrt(max(x2*a2*il2, 0.0)) + y*rr)*il2 - r1;
}
float tail(vec3 p, vec3 a, vec3 b, float r1, float r2, float bend) {
    vec3 d = b - a;
    float len = length(d);
    d /= len;
    float s = clamp(dot(p - a, d) / len, 0.0, 1.3);
    return cone(p - bend*s*s*vec3(0.0, -d.z, d.y), a, b, r1, r2);
}
float mitten(vec3 p) {
    float d = smin(ellipsoid(p - vec3(0.0, 0.038, 0.0), vec3(0.138, 0.122, 0.124)),
                   ellipsoid(p - vec3(-0.07, -0.06, 0.015), vec3(0.072, 0.088, 0.080)), 0.044);
    return smin(d, ellipsoid(p - vec3(0.07, -0.052, 0.015), vec3(0.072, 0.086, 0.080)), 0.044);
}

float bodyDistance(vec3 p) {
    float bend = motion.x;
    float d = ellipsoid(p - vec3(0.0, 0.72, 0.10), vec3(0.55, 0.52, 0.55));
    d = smin(d, tail(p, vec3(0.0, 0.76, 0.04), vec3(bend, 1.56, -0.68), 0.49, 0.020, 0.14), 0.14);
    return smin(d, tail(p, vec3(0.12, 0.76, -0.10), vec3(0.40 + bend*1.35, 1.36, -0.74), 0.25, 0.017, 0.09), 0.10) * 0.72;
}
// x is distance, y is 1 for the body and 2 for the loose parts.
vec2 map(vec3 w) {
    vec3 p = toBody(w);
    float b = bodyDistance(p);
    float loose = ellipsoid(rx(p - vec3(0.40 + motion.x*0.6, 0.94, -0.70), -0.873), vec3(0.060, 0.066, 0.225));
    loose *= 0.8;
    loose = min(loose, mitten(rz(ry(w - centerB, -yaw), -0.24 - body.w)));
    float a = mitten(rz(ry(w - centerA, -yaw*(1.0 - motion.z)), mix(0.31, 0.785, motion.z)));
    if (motion.z > 0.02) {
        vec3 back = normalize(RIGHT - UP);
        a = smin(a, cone(w, centerA, mix(centerA, tipW + back*0.060, motion.z), 0.10, 0.026), 0.06);
    }
    loose = min(loose, a);
    return b < loose ? vec2(b, 1.0) : vec2(loose, 2.0);
}
vec3 normalAt(vec3 p) {
    const vec2 e = vec2(1.0, -1.0) * 0.002;
    return normalize(e.xyy*map(p + e.xyy).x + e.yyx*map(p + e.yyx).x + e.yxy*map(p + e.yxy).x + e.xxx*map(p + e.xxx).x);
}

float eye(vec2 p, float side) {
    vec2 r = eyes.xy * (side > 0.0 ? vec2(1.0) : eyeRatio.xy);
    p -= vec2(side*0.205 + eyes.z, 0.83 + eyes.w);
    if (eyeMode > 2.5) {                       // > <
        p.x *= side;
        vec2 q = vec2(p.x + 0.055, abs(p.y));  // point faces the nose
        vec2 e = vec2(0.13, 0.115);
        return length(q - e*clamp(dot(q, e)/dot(e, e), 0.0, 1.0)) - 0.036;
    }
    if (eyeMode > 0.5) {
        float way = eyeMode < 1.5 ? 1.0 : -1.0;
        p.y = p.y*way + 0.05;
        float arc = abs(length(p) - 0.105) - 0.036;
        return max(arc, -p.y - 0.005);
    }
    float d = (length(p / r) - 1.0) * min(r.x, r.y);
    if (abs(motion.w) > 0.01) d = max(d, p.y - r.y*0.50 - p.x*side*motion.w);
    return d;
}

vec4 sampleAt(vec2 uv) {
    vec2 q = vec2(uv.x*2.0 - 1.0, 1.0 - uv.y*2.0) * FOV;
    vec3 ray = normalize(FWD + q.x*RIGHT + q.y*UP);
    float t = 2.3, nearest = 1e4, nearestT = 4.0, id = 0.0;
    for (int i = 0; i < 56; ++i) {
        vec2 hit = map(EYE + ray*t);
        if (hit.x < nearest) { nearest = hit.x; nearestT = t; }
        if (hit.x < 0.003) { id = hit.y; break; }
        t += hit.x * 0.92;
        if (t > 6.2) break;
    }
    float px = 2.0*nearestT*FOV / pixels;
    if (id > 0.0) {
        vec3 w = EYE + ray*t, n = normalAt(w), p = toBody(w);
        float light = dot(n, LIGHT);
        vec3 c = light > 0.42 ? lit.rgb : light > -0.02 ? mid.rgb : shade.rgb;
        if (id < 1.5) {
            if (light > 0.42 && dot(n, normalize(LIGHT - ray)) > 0.988 && p.y > 0.95 && p.y < 1.25 && p.z > -0.2) c = shine.rgb;
            if (p.z > 0.25) c = mix(ink.rgb, c, smoothstep(-px, px, min(eye(p.xy, 1.0), eye(p.xy, -1.0))));
        }
        return vec4(c, 1.0);
    }
    // Double outline, about two logical pixels each at the default size.
    float dark = 0.022, pale = 0.046;
    float a = 1.0 - smoothstep(pale - px, pale + px*0.5, nearest);
    float k = 1.0 - smoothstep(dark - px, dark + px, nearest);
    return vec4(mix(rim.rgb, ink.rgb, k)*a, a);
}

void main() {
    setup();
    vec2 px = vec2(1.0 / pixels);
    fragColor = (sampleAt(qt_TexCoord0 + px*vec2(-0.125, -0.375)) + sampleAt(qt_TexCoord0 + px*vec2(0.375, -0.125))
               + sampleAt(qt_TexCoord0 + px*vec2(-0.375, 0.125)) + sampleAt(qt_TexCoord0 + px*vec2(0.125, 0.375)))
              * 0.25 * qt_Opacity;
}

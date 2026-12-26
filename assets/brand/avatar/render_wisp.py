#!/usr/bin/env python3
"""
Wisp 3D Sculpted SDF Avatar — V2 Final Production Renderer
Round-orb body + curved swept primary & split-wake flame tails + slender diagonal trailing sliver
+ cute uneven detached rounded mitten hands + dark vertical oval eyes (mouthless).
Outputs into /home/joshuam/CODE/proj/wisp/avatar-3d/:
  - wisp-avatar-hero-light.png     (1024x1024, SSAA 2x2, #f3faf7 light surface)
  - wisp-avatar-hero-dark.png      (1024x1024, SSAA 2x2, #08150f dark surface)
  - wisp-avatar-light-rotation.png (1024x1024, 2x2 fixed-camera key-light rotation proof)
  - wisp-avatar-scale-check.png    (128 / 64 / 48 / 32 px legibility check, light & dark)
"""
import math
import os
import time
import numpy as np
from PIL import Image, ImageDraw, ImageFont


# Exact brand palette from Wisp-handoff.zip (assets/symbol.svg, app-icon.svg, wisp.css)
COL_HIGHLIGHT = np.array([232, 253, 245], dtype=np.float32)  # #e8fdf5 crisp mint-white highlight
COL_LIT       = np.array([108, 229, 181], dtype=np.float32)  # #6ce5b5 bright mint
COL_MID       = np.array([ 25, 151, 129], dtype=np.float32)  # #199781 mid teal
COL_SHADOW    = np.array([ 17,  86,  85], dtype=np.float32)  # #115655 deep shadow teal
COL_EYE       = np.array([ 12,  31,  23], dtype=np.float32)  # #0c1f17 dark pine-black

BG_LIGHT      = np.array([243, 250, 247], dtype=np.float32)  # #f3faf7 --wisp-base (light)
SHADOW_LIGHT  = np.array([219, 234, 227], dtype=np.float32)  # crisp flat hover shadow (light)

BG_DARK       = np.array([  8,  21,  15], dtype=np.float32)  # #08150f --wisp-base (dark)
SHADOW_DARK   = np.array([  3,  10,   7], dtype=np.float32)  # crisp flat hover shadow (dark)


def smin(a, b, k):
    h = np.maximum(k - np.abs(a - b), 0.0) / k
    return np.minimum(a, b) - h * h * k * 0.25


def sd_round_cone(p, a, b, r1, r2):
    ba = b - a
    l2 = float(np.dot(ba, ba))
    rr = float(r1 - r2)
    a2 = l2 - rr * rr
    il2 = 1.0 / l2

    pa = p - a
    y = np.sum(pa * ba, axis=-1)
    z = y - l2
    x2 = np.sum((pa * l2 - ba * y[..., None]) ** 2, axis=-1)
    y2 = y * y * l2
    z2 = z * z * l2

    k = math.copysign(1.0, rr) * rr * rr * x2 if rr != 0.0 else np.zeros_like(x2)
    d1 = np.sqrt(x2 + z2) * il2 - r2
    d2 = np.sqrt(x2 + y2) * il2 - r1
    d3 = (np.sqrt(np.maximum(x2 * a2 * il2, 0.0)) + y * rr) * il2 - r1

    cond1 = np.sign(z) * a2 * z2 > k
    cond2 = np.sign(y) * a2 * y2 < k
    return np.where(cond1, d1, np.where(cond2, d2, d3))


def sd_ellipsoid(p, c, r):
    q = p - c
    k0 = np.linalg.norm(q / r, axis=-1)
    k1 = np.linalg.norm(q / (r * r), axis=-1)
    k1 = np.maximum(k1, 1e-8)
    return k0 * (k0 - 1.0) / k1


def sd_mitten(p_loc, scale=1.0):
    """Compact sculpted rounded mitten paw (clean smooth two-lobed silhouette, zero cartoon fingers)."""
    q = p_loc / scale
    d_palm  = sd_ellipsoid(q, np.array([ 0.00,  0.038, 0.00], dtype=np.float32),
                           np.array([0.125, 0.112, 0.115], dtype=np.float32))
    d_lobe1 = sd_ellipsoid(q, np.array([-0.068, -0.062, 0.015], dtype=np.float32),
                           np.array([0.068, 0.088, 0.078], dtype=np.float32))
    d_lobe2 = sd_ellipsoid(q, np.array([ 0.068, -0.054, 0.015], dtype=np.float32),
                           np.array([0.068, 0.085, 0.078], dtype=np.float32))
    d = smin(d_palm, d_lobe1, 0.042)
    d = smin(d, d_lobe2, 0.042)
    return d * scale


def rot_y_mat(deg):
    rad = math.radians(deg)
    c, s = math.cos(rad), math.sin(rad)
    return np.array([[c, 0, s], [0, 1, 0], [-s, 0, c]], dtype=np.float32)


def rot_x_mat(deg):
    rad = math.radians(deg)
    c, s = math.cos(rad), math.sin(rad)
    return np.array([[1, 0, 0], [0, c, -s], [0, s, c]], dtype=np.float32)


def rot_z_mat(deg):
    rad = math.radians(deg)
    c, s = math.cos(rad), math.sin(rad)
    return np.array([[c, -s, 0], [s, c, 0], [0, 0, 1]], dtype=np.float32)


# Character orientation: local +Z = front face, +Y = up, +X = character-left (camera-near side)
CHAR_YAW_DEG = -43.0
R_CHAR_TO_WORLD = rot_y_mat(CHAR_YAW_DEG)
R_WORLD_TO_CHAR = R_CHAR_TO_WORLD.T

# 1. Plump round-ish orb core
ORB_C = np.array([0.00, 0.72, 0.10], dtype=np.float32)
ORB_R = np.array([0.52, 0.50, 0.52], dtype=np.float32)

# 2. Primary swept flame tail — emerges seamlessly from orb sweeping diagonally UP-AND-BACK
TAIL1_A  = np.array([0.00, 0.76,  0.04], dtype=np.float32)
TAIL1_B  = np.array([0.00, 1.56, -0.68], dtype=np.float32)
TAIL1_R1 = 0.49
TAIL1_R2 = 0.018

_t1_vec = TAIL1_B - TAIL1_A
_t1_len = float(np.linalg.norm(_t1_vec))
_t1_dir = _t1_vec / _t1_len
_t1_perp = np.array([0.0, -_t1_dir[2], _t1_dir[1]], dtype=np.float32)

# 3. Secondary split-wake flame tail — sleeker pointed fork forming curved crescent split wake
TAIL2_A  = np.array([0.00, 0.74, -0.18], dtype=np.float32)
TAIL2_B  = np.array([0.00, 1.24, -1.04], dtype=np.float32)
TAIL2_R1 = 0.25
TAIL2_R2 = 0.015

_t2_vec = TAIL2_B - TAIL2_A
_t2_len = float(np.linalg.norm(_t2_vec))
_t2_dir = _t2_vec / _t2_len
_t2_perp = np.array([0.0, -_t2_dir[2], _t2_dir[1]], dtype=np.float32)

# 4. Detached sleek trailing wisp sliver — elongated diagonal shard aligned with flame wake
SLIVER_C = np.array([0.04, 0.62, -1.16], dtype=np.float32)
SLIVER_R = np.array([0.052, 0.058, 0.255], dtype=np.float32)
R_SLIVER = rot_x_mat(-50.0) @ rot_y_mat(6.0)

# 5. Detached floating rounded mitten hands (clean air gaps, uneven heights, near hand noticeably larger)
NEAR_HAND_C = np.array([ 0.78, 0.43,  0.22], dtype=np.float32)
NEAR_HAND_S = 1.08
R_NEAR_HAND = rot_y_mat(22.0) @ rot_z_mat(-14.0) @ rot_x_mat(14.0)

FAR_HAND_C  = np.array([-0.87, 0.74,  0.24], dtype=np.float32)
FAR_HAND_S  = 0.86
R_FAR_HAND  = rot_y_mat(-24.0) @ rot_z_mat(18.0) @ rot_x_mat(-8.0)


def eval_wisp_sdf(p_world):
    p = p_world @ R_WORLD_TO_CHAR.T

    d_orb = sd_ellipsoid(p, ORB_C, ORB_R)

    pa1 = p - TAIL1_A
    s1 = np.clip(np.sum(pa1 * _t1_dir, axis=-1) / _t1_len, 0.0, 1.3)
    q1 = p - (0.14 * (s1 ** 2.1))[..., None] * _t1_perp
    d_tail1 = sd_round_cone(q1, TAIL1_A, TAIL1_B, TAIL1_R1, TAIL1_R2)
    d_tail1 += 0.055 * np.sin(np.pi * np.clip(s1, 0.0, 1.0)) * (s1 ** 1.1)

    d_body = smin(d_orb, d_tail1, 0.14)

    pa2 = p - TAIL2_A
    s2 = np.clip(np.sum(pa2 * _t2_dir, axis=-1) / _t2_len, 0.0, 1.3)
    q2 = p - (0.09 * (s2 ** 2.0))[..., None] * _t2_perp
    d_tail2 = sd_round_cone(q2, TAIL2_A, TAIL2_B, TAIL2_R1, TAIL2_R2)
    d_tail2 += 0.032 * np.sin(np.pi * np.clip(s2, 0.0, 1.0)) * (s2 ** 1.0)

    d_body = smin(d_body, d_tail2, 0.13)
    d_body *= 0.72

    p_nh = (p - NEAR_HAND_C) @ R_NEAR_HAND.T
    d_nh = sd_mitten(p_nh, NEAR_HAND_S)

    p_fh = (p - FAR_HAND_C) @ R_FAR_HAND.T
    d_fh = sd_mitten(p_fh, FAR_HAND_S)
    d_hands = np.minimum(d_nh, d_fh)

    p_sl = (p - SLIVER_C) @ R_SLIVER.T
    d_sliver = sd_ellipsoid(p_sl, np.zeros(3, dtype=np.float32), SLIVER_R)

    d_total = np.minimum(d_body, np.minimum(d_hands, d_sliver))
    part_id = np.where(d_body <= d_hands, 1, 2)
    part_id = np.where(d_sliver < np.minimum(d_body, d_hands), 3, part_id)
    return d_total, part_id


def eval_sdf_only(p_world):
    d, _ = eval_wisp_sdf(p_world)
    return d


def calc_normals(p_world, eps=1.0e-3):
    ex = np.array([eps, 0.0, 0.0], dtype=np.float32)
    ey = np.array([0.0, eps, 0.0], dtype=np.float32)
    ez = np.array([0.0, 0.0, eps], dtype=np.float32)
    nx = eval_sdf_only(p_world + ex) - eval_sdf_only(p_world - ex)
    ny = eval_sdf_only(p_world + ey) - eval_sdf_only(p_world - ey)
    nz = eval_sdf_only(p_world + ez) - eval_sdf_only(p_world - ez)
    n = np.stack([nx, ny, nz], axis=-1)
    return n / np.maximum(np.linalg.norm(n, axis=-1, keepdims=True), 1e-8)


def is_eye_mask(p_world, part_id):
    p = p_world @ R_WORLD_TO_CHAR.T
    valid = (part_id == 1) & (p[..., 2] > 0.34)

    ey_c_y = 0.72
    ey_sep = 0.144
    rx = 0.065
    ry = 0.114

    # Clean mint breathing room beside the far eye while staying clearly off-center in 3/4 view
    e1 = ((p[..., 0] - (ey_sep + 0.065)) / rx) ** 2 + ((p[..., 1] - ey_c_y) / ry) ** 2
    e2 = ((p[..., 0] + (ey_sep - 0.065)) / rx) ** 2 + ((p[..., 1] - ey_c_y) / ry) ** 2
    return valid & ((e1 <= 1.0) | (e2 <= 1.0))


HERO_CAM_POS    = np.array([0.00, 2.38, 3.85], dtype=np.float32)
HERO_CAM_TARGET = np.array([0.14, 0.78, -0.18], dtype=np.float32)
HERO_FOV_DEG    = 35.0


def render_image(
    width=1024,
    height=1024,
    ssaa=2,
    cam_pos=HERO_CAM_POS,
    cam_target=HERO_CAM_TARGET,
    fov_deg=HERO_FOV_DEG,
    light_az_deg=-38.0,
    light_el_deg=42.0,
    dark_mode=False,
):
    t0 = time.time()
    W = width * ssaa
    H = height * ssaa

    forward = cam_target - cam_pos
    forward = forward / np.linalg.norm(forward)
    world_up = np.array([0.0, 1.0, 0.0], dtype=np.float32)
    right = np.cross(forward, world_up)
    right = right / np.linalg.norm(right)
    up = np.cross(right, forward)

    xs = (np.arange(W, dtype=np.float32) + 0.5) / W * 2.0 - 1.0
    ys = 1.0 - (np.arange(H, dtype=np.float32) + 0.5) / H * 2.0
    aspect = W / H
    scale = math.tan(math.radians(fov_deg * 0.5))
    gx, gy = np.meshgrid(xs * aspect * scale, ys * scale)

    rd = forward[None, None, :] + gx[..., None] * right[None, None, :] + gy[..., None] * up[None, None, :]
    rd /= np.linalg.norm(rd, axis=-1, keepdims=True)
    ro = np.broadcast_to(cam_pos[None, None, :], rd.shape).copy()

    az = math.radians(light_az_deg)
    el = math.radians(light_el_deg)
    light_dir = np.array([
        math.cos(el) * math.sin(az),
        math.sin(el),
        math.cos(el) * math.cos(az),
    ], dtype=np.float32)
    light_dir /= np.linalg.norm(light_dir)

    bg_col = BG_DARK if dark_mode else BG_LIGHT
    sh_col = SHADOW_DARK if dark_mode else SHADOW_LIGHT
    img = np.broadcast_to(bg_col[None, None, :], (H, W, 3)).copy()

    t_floor = np.where(rd[..., 1] < -1e-4, -ro[..., 1] / np.minimum(rd[..., 1], -1e-4), -1.0)
    hit_floor = (t_floor > 0.0) & (t_floor < 25.0)
    pf = ro + np.maximum(t_floor, 0.0)[..., None] * rd
    pf_loc = pf @ R_WORLD_TO_CHAR.T
    lx_loc = light_dir @ R_WORLD_TO_CHAR.T
    sh_off_x = -0.14 * lx_loc[0]
    sh_off_z = -0.14 * lx_loc[2]
    oval = ((pf_loc[..., 0] - sh_off_x) / 0.56) ** 2 + ((pf_loc[..., 2] + 0.10 - sh_off_z) / 0.72) ** 2
    img[hit_floor & (oval <= 1.0)] = sh_col

    bs_c = np.array([0.18, 0.85, -0.25], dtype=np.float32)
    bs_r = 2.45
    oc = ro - bs_c
    b = np.sum(oc * rd, axis=-1)
    c = np.sum(oc * oc, axis=-1) - bs_r * bs_r
    disc = b * b - c
    idx = np.flatnonzero(disc >= 0.0)

    if len(idx) > 0:
        ro_a = ro.reshape(-1, 3)[idx]
        rd_a = rd.reshape(-1, 3)[idx]
        b_a = b.reshape(-1)[idx]
        disc_a = disc.reshape(-1)[idx]

        t = np.maximum(-b_a - np.sqrt(np.maximum(disc_a, 0.0)), 0.0)
        t_max = -b_a + np.sqrt(np.maximum(disc_a, 0.0))

        hit = np.zeros(len(idx), dtype=bool)
        alive = np.ones(len(idx), dtype=bool)

        for _ in range(180):
            if not np.any(alive):
                break
            a_idx = np.flatnonzero(alive)
            p_cur = ro_a[a_idx] + t[a_idx, None] * rd_a[a_idx]
            d = eval_sdf_only(p_cur)
            eps_hit = 0.00040 * t[a_idx]
            newly_hit = d < eps_hit
            hit[a_idx[newly_hit]] = True
            t[a_idx] += np.maximum(d * 0.90, eps_hit)
            out = (t[a_idx] > t_max[a_idx]) | newly_hit
            alive[a_idx[out]] = False

        hit_local = np.flatnonzero(hit)
        if len(hit_local) > 0:
            p_hit = ro_a[hit_local] + t[hit_local, None] * rd_a[hit_local]
            _, part_id = eval_wisp_sdf(p_hit)
            N = calc_normals(p_hit)
            V = -rd_a[hit_local]

            ndotl = np.sum(N * light_dir[None, :], axis=-1)
            col = np.empty((len(hit_local), 3), dtype=np.float32)
            col[:] = COL_SHADOW
            col[ndotl > -0.02] = COL_MID
            col[ndotl >  0.42] = COL_LIT

            H_vec = light_dir[None, :] + V
            H_vec /= np.maximum(np.linalg.norm(H_vec, axis=-1, keepdims=True), 1e-8)
            ndoth = np.sum(N * H_vec, axis=-1)
            p_hit_loc = p_hit @ R_WORLD_TO_CHAR.T
            spec_mask = (
                (part_id == 1)
                & (ndotl > 0.42)
                & (ndoth > 0.989)
                & (p_hit_loc[..., 1] > 0.78)
                & (p_hit_loc[..., 2] > -0.18)
            )
            col[spec_mask] = COL_HIGHLIGHT

            col[is_eye_mask(p_hit, part_id)] = COL_EYE

            img_flat = img.reshape(-1, 3)
            img_flat[idx[hit_local]] = col

    if ssaa > 1:
        img = img.reshape(height, ssaa, width, ssaa, 3).mean(axis=(1, 3))

    out = Image.fromarray(np.clip(np.round(img), 0, 255).astype(np.uint8))
    print(f"Rendered {width}x{height} (ssaa={ssaa}) az={light_az_deg} el={light_el_deg} in {time.time() - t0:.2f}s")
    return out


def load_font(size):
    for p in [
        "/home/joshuam/.gemini/antigravity-cli/brain/116c2c96-78b0-46f1-a1a2-4f409348363c/scratch/handoff/type/DMMono_400Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ]:
        if os.path.exists(p):
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


if __name__ == "__main__":
    out_dir = "/home/joshuam/CODE/proj/wisp/avatar-3d"
    os.makedirs(out_dir, exist_ok=True)

    im_light = render_image(width=1024, height=1024, ssaa=2, light_az_deg=-38.0, light_el_deg=42.0, dark_mode=False)
    im_light.save(f"{out_dir}/wisp-avatar-hero-light.png")

    im_dark = render_image(width=1024, height=1024, ssaa=2, light_az_deg=-38.0, light_el_deg=42.0, dark_mode=True)
    im_dark.save(f"{out_dir}/wisp-avatar-hero-dark.png")

    angles = [
        (-45.0, 42.0, "KEY LIGHT -45° / 42°"),
        ( 15.0, 48.0, "KEY LIGHT +15° / 48°"),
        ( 65.0, 38.0, "KEY LIGHT +65° / 38°"),
        (-115.0, 36.0, "KEY LIGHT -115° / 36°"),
    ]
    tile_sz = 512
    sheet = Image.new("RGB", (tile_sz * 2, tile_sz * 2), (243, 250, 247))
    draw = ImageDraw.Draw(sheet)
    font = load_font(15)
    positions = [(0, 0), (tile_sz, 0), (0, tile_sz), (tile_sz, tile_sz)]
    for (az, el, label), (px, py) in zip(angles, positions):
        tile = render_image(width=tile_sz, height=tile_sz, ssaa=2, light_az_deg=az, light_el_deg=el, dark_mode=False)
        sheet.paste(tile, (px, py))
        draw.text((px + 22, py + 18), label, fill=(63, 88, 76), font=font)
    draw.line([(tile_sz, 0), (tile_sz, tile_sz * 2)], fill=(227, 239, 233), width=2)
    draw.line([(0, tile_sz), (tile_sz * 2, tile_sz)], fill=(227, 239, 233), width=2)
    sheet.save(f"{out_dir}/wisp-avatar-light-rotation.png")

    sizes = [128, 64, 48, 32]
    sw, sh = 560, 440
    sc = Image.new("RGB", (sw, sh), (243, 250, 247))
    sc_draw = ImageDraw.Draw(sc)
    sc_draw.rectangle([(0, sh // 2), (sw, sh)], fill=(8, 21, 15))
    f_lbl = load_font(13)
    sc_draw.text((28, 20), "01 / LIGHT SCALE CHECK", fill=(63, 88, 76), font=f_lbl)
    sc_draw.text((28, sh // 2 + 20), "02 / DARK SCALE CHECK", fill=(171, 195, 183), font=f_lbl)
    x_cursor = 42
    for sz in sizes:
        res_l = im_light.resize((sz, sz), Image.Resampling.LANCZOS)
        res_d = im_dark.resize((sz, sz), Image.Resampling.LANCZOS)
        y_l = 52 + (128 - sz) // 2
        y_d = sh // 2 + 52 + (128 - sz) // 2
        sc.paste(res_l, (x_cursor, y_l))
        sc.paste(res_d, (x_cursor, y_d))
        sc_draw.text((x_cursor + sz // 2 - 14, 188), f"{sz}px", fill=(63, 88, 76), font=f_lbl)
        sc_draw.text((x_cursor + sz // 2 - 14, sh // 2 + 188), f"{sz}px", fill=(171, 195, 183), font=f_lbl)
        x_cursor += sz + 52
    sc.save(f"{out_dir}/wisp-avatar-scale-check.png")
    print("All V2 production renders complete!")

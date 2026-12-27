struct Uniforms {
    progress: f32,
    effect: u32,
    hex_rings: f32,
    angle_deg: f32,
    out_size: vec2<f32>,
    a_size: vec2<f32>,
    b_size: vec2<f32>,
    wave_scale: vec2<f32>,
    center: vec2<f32>,
}

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var tex_a: texture_2d<f32>;
@group(0) @binding(2) var tex_b: texture_2d<f32>;
@group(0) @binding(3) var sam: sampler;

struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VertexOut {
    var out: VertexOut;
    let x = f32(i32(i & 1u) * 4 - 1);
    let y = f32(i32(i >> 1u) * 4 - 1);
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>(x * 0.5 + 0.5, 1.0 - (y * 0.5 + 0.5));
    return out;
}

fn cover_uv(uv: vec2<f32>, tex_size: vec2<f32>) -> vec2<f32> {
    let out_aspect = u.out_size.x / max(u.out_size.y, 1.0);
    let tex_aspect = tex_size.x / max(tex_size.y, 1.0);
    var r = uv;
    if (tex_aspect > out_aspect) {
        let scale = out_aspect / tex_aspect;
        r.x = (uv.x - 0.5) * scale + 0.5;
    } else {
        let scale = tex_aspect / out_aspect;
        r.y = (uv.y - 0.5) * scale + 0.5;
    }
    return clamp(r, vec2<f32>(0.0), vec2<f32>(1.0));
}

fn honeycomb_revealed(uv: vec2<f32>, progress: f32) -> bool {
    let aspect = u.out_size.x / max(u.out_size.y, 1.0);
    let p = (uv - vec2<f32>(0.5)) * vec2<f32>(aspect, 1.0) * u.hex_rings * 2.0;
    let qf = 0.57735 * p.x - 0.33333 * p.y;
    let rf = 0.66667 * p.y;
    let sf = -qf - rf;
    var q = round(qf);
    var r = round(rf);
    let s = round(sf);
    let q_diff = abs(q - qf);
    let r_diff = abs(r - rf);
    let s_diff = abs(s - sf);
    if (q_diff > r_diff && q_diff > s_diff) {
        q = -r - s;
    } else if (r_diff > s_diff) {
        r = -q - s;
    }
    let d = max(abs(q), max(abs(r), abs(q + r)));
    let threshold = d / max(u.hex_rings, 1.0);
    return threshold <= progress;
}

// awww v0.12.1 Wave geometry (daemon/src/animations/transitions.rs:217-285):
// center (w/2, h/2), R = diag/2, start_offset=(|sin|*w+|cos|*h)*2,
// end_offset=R^2*2, offset=mix(start,end,p),
// f = sin((x*sin+y*cos)/scale_x)*scale_y (0 when scale_x == 0),
// rhs = f - R + offset/R; revealed iff y*sin - x*cos <= rhs.
// Used by both wipe (wave_scale=(0,0)) and wave (wave_scale=(20,20)).
fn wave_revealed(uv: vec2<f32>, progress: f32) -> bool {
    let w = u.out_size.x;
    let h = u.out_size.y;
    let px = uv * u.out_size;
    let x = px.x - w * 0.5;
    let y = px.y - h * 0.5;
    let ang = u.angle_deg * 0.017453292519943295;
    let sn = sin(ang);
    let cs = cos(ang);
    let r = length(u.out_size) * 0.5;
    let start_off = (abs(sn) * w + abs(cs) * h) * 2.0;
    let end_off = r * r * 2.0;
    let offset = mix(start_off, end_off, progress);
    var f = 0.0;
    if (u.wave_scale.x != 0.0) {
        f = sin((x * sn + y * cs) / u.wave_scale.x) * u.wave_scale.y;
    }
    let rhs = f - r + offset / r;
    return (y * sn - x * cs) <= rhs;
}

// Farthest corner distance from `center` in aspect-corrected UV space
// (the same space as `disc_dist`; ratio equals awww's pixel radius/farthest).
fn farthest_aspect_dist(center: vec2<f32>) -> f32 {
    let aspect = u.out_size.x / max(u.out_size.y, 1.0);
    let ax = vec2<f32>(aspect, 1.0);
    let d00 = length((vec2<f32>(0.0, 0.0) - center) * ax);
    let d10 = length((vec2<f32>(1.0, 0.0) - center) * ax);
    let d01 = length((vec2<f32>(0.0, 1.0) - center) * ax);
    let d11 = length((vec2<f32>(1.0, 1.0) - center) * ax);
    return max(max(d00, d10), max(d01, d11));
}

fn disc_dist(uv: vec2<f32>, center: vec2<f32>) -> f32 {
    let aspect = u.out_size.x / max(u.out_size.y, 1.0);
    return length((uv - center) * vec2<f32>(aspect, 1.0));
}

@fragment
fn fs(in: VertexOut) -> @location(0) vec4<f32> {
    let uv = in.uv;
    let p = clamp(u.progress, 0.0, 1.0);
    let a = textureSample(tex_a, sam, cover_uv(uv, u.a_size));
    var b_uv = cover_uv(uv, u.b_size);
    var revealed = true;
    var direct_mix = false;

    switch u.effect {
        case 0u { // fade
            direct_mix = true;
        }
        case 1u { // wipe
            revealed = wave_revealed(uv, p);
        }
        case 2u { // disc
            let aspect = u.out_size.x / max(u.out_size.y, 1.0);
            let d = length((uv - vec2<f32>(0.5)) * vec2<f32>(aspect, 1.0));
            revealed = d <= p * 0.75;
        }
        case 3u { // grow: disc mask, radius 0 -> farthest corner (awww Grow)
            revealed = disc_dist(uv, u.center) <= p * farthest_aspect_dist(u.center);
        }
        case 4u { // stripes
            revealed = fract(uv.x * 8.0) <= p;
        }
        case 5u { // wave: awww Wave with wave_scale(20,20)
            revealed = wave_revealed(uv, p);
        }
        case 6u { // honeycomb
            revealed = honeycomb_revealed(uv, p);
        }
        case 7u { // none: instant full B
            revealed = true;
        }
        case 8u { // simple: quantized mix (approximates per-byte step 2)
            let pq = floor(p * 127.0 + 0.5) / 127.0;
            direct_mix = true;
            return mix(a, textureSample(tex_b, sam, b_uv), pq);
        }
        case 9u { // outer: reverse disc, outside pixels revealed
            let far = farthest_aspect_dist(u.center);
            revealed = disc_dist(uv, u.center) > (1.0 - p) * far;
        }
        default {
            direct_mix = true;
        }
    }

    if (direct_mix) {
        return mix(a, textureSample(tex_b, sam, b_uv), p);
    }
    if (revealed) {
        return textureSample(tex_b, sam, b_uv);
    }
    return a;
}

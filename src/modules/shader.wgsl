struct Uniforms {
    progress: f32,
    effect: u32,
    hex_rings: f32,
    _pad: u32,
    out_size: vec2<f32>,
    a_size: vec2<f32>,
    b_size: vec2<f32>,
    _pad2: vec2<f32>,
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
            revealed = uv.x <= p;
        }
        case 2u { // disc
            let aspect = u.out_size.x / max(u.out_size.y, 1.0);
            let d = length((uv - vec2<f32>(0.5)) * vec2<f32>(aspect, 1.0));
            revealed = d <= p * 0.75;
        }
        case 3u { // grow
            let c = vec2<f32>(0.5);
            let local = c + (uv - c) / (0.2 + 0.8 * p);
            b_uv = cover_uv(local, u.b_size);
            revealed = all(local >= vec2<f32>(0.0)) && all(local <= vec2<f32>(1.0));
        }
        case 4u { // stripes
            revealed = fract(uv.x * 8.0) <= p;
        }
        case 5u { // wave
            let w = uv.x + sin(uv.y * 18.0) * 0.06;
            revealed = w <= p;
        }
        case 6u { // honeycomb
            revealed = honeycomb_revealed(uv, p);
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

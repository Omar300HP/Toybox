// ToyBox Smash scene shader.
//
// The render target is a NON-sRGB (UNORM) format, so every entry point
// writes gamma-encoded (sRGB) values itself. This matches what egui-wgpu
// writes to the same target ("gamma framebuffer" path).
//
// Entry points:
//   vs_bg / fs_bg         full-screen gradient + soft glow
//   vs_bubble / fs_bubble drifting soft bokeh bubbles (instanced quads)
//   vs_shadow / fs_shadow soft blob shadow quads under toys
//   vs_toy / fs_toy       glossy vinyl toys and confetti gems

struct Globals {
    view_proj: mat4x4<f32>,
    camera_pos: vec4<f32>,
    light_dir: vec4<f32>,  // xyz direction towards the light, w intensity
    sky: vec4<f32>,        // linear hemisphere color from above
    ground: vec4<f32>,     // linear hemisphere color from below
    rim: vec4<f32>,        // linear rim color, w strength
    bg_top: vec4<f32>,     // sRGB gradient top
    bg_bottom: vec4<f32>,  // sRGB gradient bottom
    shadow: vec4<f32>,     // sRGB shadow tint
    params: vec4<f32>,     // x time (s), y aspect
};

@group(0) @binding(0) var<uniform> g: Globals;

// ---------------------------------------------------------------- background

struct BgOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_bg(@builtin(vertex_index) i: u32) -> BgOut {
    // One triangle covering the screen.
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var out: BgOut;
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

@fragment
fn fs_bg(in: BgOut) -> @location(0) vec4<f32> {
    let aspect = g.params.y;
    let t = smoothstep(0.0, 1.0, in.uv.y);
    var col = mix(g.bg_top.rgb, g.bg_bottom.rgb, t);

    // Soft glow behind the play area.
    let glow_d = length(vec2<f32>((in.uv.x - 0.5) * aspect, (in.uv.y - 0.55) * 1.6));
    col = mix(col, vec3<f32>(1.0), 0.18 * (1.0 - smoothstep(0.0, 0.9, glow_d)));
    return vec4<f32>(col, 1.0);
}

// ---------------------------------------------------------------- bubbles
//
// Slowly rising bokeh bubbles: one small alpha-blended quad per bubble (14
// instances x 6 vertices), so the full-screen pass stays trivial. The three
// per-bubble random numbers are hashed on the CPU (a sin() hash of this kind
// is not reproducible between GPUs) and arrive as instance data:
// (h1, h2, h3, index).

struct BubbleOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) corner: vec2<f32>,
    @location(1) @interpolate(flat) strength: f32,
};

@vertex
fn vs_bubble(@builtin(vertex_index) vi: u32, @location(0) h: vec4<f32>) -> BubbleOut {
    let time = g.params.x;
    let aspect = g.params.y;
    let h1 = h.x;
    let h2 = h.y;
    let h3 = h.z;
    let fk = h.w;
    let radius = mix(0.035, 0.12, h1 * h1);
    let speed = mix(0.010, 0.028, h2);
    let cx = (h3 + 0.03 * sin(time * 0.35 + fk * 1.7)) * aspect;
    let cy = 1.2 - fract(h2 * 5.0 + time * speed) * 1.45;

    var order = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u);
    let idx = order[vi];
    let corner = vec2<f32>(f32(idx & 1u), f32(idx >> 1u)) * 2.0 - vec2<f32>(1.0);
    // Bubble space: x in [0, aspect], y in [0, 1] downwards (like uv * aspect).
    let p = vec2<f32>(cx, cy) + corner * radius;

    var out: BubbleOut;
    out.pos = vec4<f32>(p.x / aspect * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
    out.corner = corner;
    out.strength = mix(0.6, 1.0, h1);
    return out;
}

@fragment
fn fs_bubble(in: BubbleOut) -> @location(0) vec4<f32> {
    // Distance from the center in units of the radius.
    let d = length(in.corner);
    let disc = 1.0 - smoothstep(0.82, 1.0, d);
    let edge = smoothstep(0.45, 0.95, d);
    let a = disc * (0.10 + 0.12 * edge) * in.strength;
    return vec4<f32>(1.0, 1.0, 1.0, a);
}

// ---------------------------------------------------------------- meshes

struct VertexIn {
    @location(0) pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec3<f32>,
};

struct InstanceIn {
    @location(3) m0: vec4<f32>,
    @location(4) m1: vec4<f32>,
    @location(5) m2: vec4<f32>,
    @location(6) m3: vec4<f32>,
    @location(7) color: vec4<f32>,
};

// ---------------------------------------------------------------- shadows

struct ShadowOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) alpha: f32,
};

@vertex
fn vs_shadow(v: VertexIn, inst: InstanceIn) -> ShadowOut {
    let model = mat4x4<f32>(inst.m0, inst.m1, inst.m2, inst.m3);
    var out: ShadowOut;
    out.pos = g.view_proj * model * vec4<f32>(v.pos, 1.0);
    out.local = v.pos.xz;
    out.alpha = inst.color.a;
    return out;
}

@fragment
fn fs_shadow(in: ShadowOut) -> @location(0) vec4<f32> {
    let r = length(in.local);
    let falloff = 1.0 - smoothstep(0.0, 1.0, r);
    return vec4<f32>(g.shadow.rgb, in.alpha * falloff * falloff);
}

// ---------------------------------------------------------------- toys

struct ToyOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) albedo: vec3<f32>,
    @location(3) glow: f32,
};

@vertex
fn vs_toy(v: VertexIn, inst: InstanceIn) -> ToyOut {
    let model = mat4x4<f32>(inst.m0, inst.m1, inst.m2, inst.m3);
    let world = model * vec4<f32>(v.pos, 1.0);
    // Inverse-transpose for rotation * scale: divide by squared axis scales.
    let m3 = mat3x3<f32>(inst.m0.xyz, inst.m1.xyz, inst.m2.xyz);
    let s2 = max(vec3<f32>(dot(inst.m0.xyz, inst.m0.xyz), dot(inst.m1.xyz, inst.m1.xyz), dot(inst.m2.xyz, inst.m2.xyz)), vec3<f32>(1e-8));
    var out: ToyOut;
    out.pos = g.view_proj * world;
    out.world_pos = world.xyz;
    out.normal = m3 * (v.normal / s2);
    out.albedo = v.color * inst.color.rgb;
    out.glow = inst.color.a;
    return out;
}

@fragment
fn fs_toy(in: ToyOut, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    var n = normalize(in.normal);
    if (!front) {
        n = -n;
    }
    let v = normalize(g.camera_pos.xyz - in.world_pos);
    let l = normalize(g.light_dir.xyz);
    let h = normalize(l + v);

    // Wrapped, slightly stylized diffuse for a soft plush look.
    let ndl = dot(n, l);
    let wrapped = clamp((ndl + 0.4) / 1.4, 0.0, 1.0);
    let diffuse = mix(wrapped, smoothstep(0.1, 0.9, wrapped), 0.35);

    // Hemisphere ambient.
    let ambient = mix(g.ground.rgb, g.sky.rgb, n.y * 0.5 + 0.5) * 0.6;

    // Glossy vinyl clear-coat highlight.
    // (pow(x, 64) as six squarings: same value, much cheaper on software
    // rasterizers.)
    let nh = max(dot(n, h), 0.0);
    let nh2 = nh * nh;
    let nh4 = nh2 * nh2;
    let nh8 = nh4 * nh4;
    let nh16 = nh8 * nh8;
    let nh32 = nh16 * nh16;
    let spec = nh32 * nh32 * 0.5;

    // Fresnel rim light.
    let edge = 1.0 - max(dot(n, v), 0.0);
    let fresnel = edge * edge * edge * g.rim.w;

    var lit = in.albedo * (ambient + diffuse * g.light_dir.w * 0.8)
        + vec3<f32>(1.0, 0.98, 0.95) * spec
        + g.rim.rgb * fresnel;

    // Glow: pop-in flash on toys, self-lit sparkles.
    lit = mix(lit, in.albedo * 1.2 + vec3<f32>(0.25), in.glow);

    // Gentle tone curve (extended Reinhard, white point 2), then gamma.
    let mapped = lit * (vec3<f32>(1.0) + lit / 4.0) / (vec3<f32>(1.0) + lit);
    return vec4<f32>(pow(clamp(mapped, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / 2.2)), 1.0);
}

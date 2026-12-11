struct InstanceIn {
    @location(0) rect_norm: vec4<f32>, // x, y, w, h in [0..1]
    @location(1) color: vec4<f32>,
    @location(2) node_id: u32,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local_uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32, inst: InstanceIn) -> VsOut {
    var unit = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(1.0, 0.0),
    );
    let u = unit[idx];
    let x = inst.rect_norm.x + u.x * inst.rect_norm.z;
    let y = inst.rect_norm.y + u.y * inst.rect_norm.w;
    let ndc = vec2<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0);

    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.local_uv = u;
    out.color = inst.color;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // Crisp hollow border around each interactive control + subtle translucent fill.
    let border = 0.04;
    let on_edge = in.local_uv.x < border
        || in.local_uv.x > (1.0 - border)
        || in.local_uv.y < border
        || in.local_uv.y > (1.0 - border);
    if (on_edge) {
        return in.color;
    }
    return vec4<f32>(in.color.rgb, 0.10);
}

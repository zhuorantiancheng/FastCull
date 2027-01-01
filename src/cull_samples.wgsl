// Small registration image plus a full-resolution high-pass measurement.
// sqrt(Y) makes the shot noise approximately independent of brightness.
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var<storage,read_write> grid: array<vec2<f32>>;
@group(0) @binding(2) var<uniform> logical: vec4<u32>;

fn light(pos: vec2<i32>) -> f32 {
    var xy = clamp(pos, vec2<i32>(0), vec2<i32>(logical.xy) - 1);
    let width = i32(textureDimensions(scene).x);
    if width != i32(logical.x) {
        let index = xy.y * i32(logical.x) + xy.x;
        xy = vec2<i32>(index % width, index / width);
    }
    let rgb = textureLoad(scene, xy, 0).rgb;
    return sqrt(max(0., dot(rgb, vec3<f32>(0.2880402, 0.7118741, 0.0000857))));
}

@compute @workgroup_size(16,8)
fn measure(@builtin(global_invocation_id) id: vec3<u32>) {
    let step = vec2<f32>(logical.xy) / vec2<f32>(768., 512.);
    let center = (vec2<f32>(id.xy) + 0.5) * step;
    var sum = 0.;
    for (var y = 0; y < 4; y++) {
        for (var x = 0; x < 4; x++) {
            let uv = center + (vec2<f32>(f32(x),f32(y)) - 1.5) * (step * 0.25);
            sum += light(vec2<i32>(uv));
        }
    }
    let a = vec2<i32>(center);
    let dx = vec2<i32>(2,0);
    let dy = vec2<i32>(0,2);
    let surround = (light(a-dx) + light(a+dx) + light(a-dy) + light(a+dy)) * 0.25;
    grid[id.y * 768u + id.x] = vec2<f32>(sum / 16., abs(light(a) - surround));
}

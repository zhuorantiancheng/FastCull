// Shared by standalone geometry and the final pass for unrotated frames.
struct Geometry {
    size:vec4<u32>, // source w/h, output w/h
    uv01:vec4<f32>, uv23:vec4<f32>,
    row0:vec4<f32>, row1:vec4<f32>, row2:vec4<f32>,
    correction:vec4<f32>, limits:vec4<f32>,
}
fn prophoto(rgb:vec3<f32>)->vec3<f32> {
    let v=rgb*g.correction.xyz;
    let out=vec3<f32>(dot(g.row0.xyz,v),dot(g.row1.xyz,v),dot(g.row2.xyz,v));
    if(any(abs(out)>=vec3<f32>(g.limits.x)) || any(out!=out)) {atomicStore(&invalid,1u);}
    return out;
}

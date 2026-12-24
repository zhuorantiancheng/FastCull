// Convert one camera stripe, including the chroma filter's overlap. The
// scale is the same f32 used by decode_linear_bytes. No EV or tone is baked in.
struct CameraParams {
    width:u32, rows:u32, start:u32, height:u32,
    factor:f32, first:u32, last:u32, pad:u32
}
@group(0) @binding(0) var<storage,read> camera:array<vec2<u32>>;
@group(0) @binding(1) var<storage,read_write> grey:array<f32>;
@group(0) @binding(2) var<storage,read_write> rgb:array<f32>;
@group(0) @binding(3) var<uniform> p:CameraParams;

@compute @workgroup_size(16,8)
fn unpack_camera(@builtin(global_invocation_id) id:vec3<u32>) {
    if(id.x>=p.width || id.y>=p.rows){return;}
    let i=id.y*p.width+id.x;
    let v=camera[i];
    let c=vec3<f32>(vec3<u32>(v.x&65535u,v.x>>16u,v.y&65535u))*p.factor;
    rgb[3u*i]=c.x; rgb[3u*i+1u]=c.y; rgb[3u*i+2u]=c.z;
}

// Sample before denoising, at exactly the same pixel centres as GreySampler.
@compute @workgroup_size(16,8)
fn sample_camera(@builtin(global_invocation_id) id:vec3<u32>) {
    let dims=vec2<u32>(p.width,p.height);
    let grid=min(dims,vec2<u32>(128u));
    if(any(id.xy>=grid)){return;}
    let pos=(2u*id.xy+vec2<u32>(1u))*dims/(2u*grid);
    if(pos.y<p.first || pos.y>=p.last){return;}
    let i=((pos.y-p.start)*p.width+pos.x)*3u;
    let j=(id.y*grid.x+id.x)*3u;
    grey[j]=rgb[i]; grey[j+1u]=rgb[i+1u]; grey[j+2u]=rgb[i+2u];
}

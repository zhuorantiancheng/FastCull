// Same display formulas as raw_preview::evaluate_scene. Input stays float32
// ProPhoto/D50 until the final display transform. No sRGB texture auto-decode.
struct Params {
    bounds: vec4<f32>,
    uv01: vec4<f32>,
    uv23: vec4<f32>,
    tone: vec4<f32>,
    chroma: vec4<f32>,
    wb_gain: vec4<f32>,
    look_dims: vec4<f32>,
    display_info: vec4<f32>,
    extra_look_dims: vec4<f32>,
    hue_sat_dims: vec4<f32>,
    packed_source: vec4<f32>,
    cull: vec4<f32>,
}
@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var<storage, read> curve: array<f32>;
@group(0) @binding(2) var<storage, read> look_table: array<vec4<f32>>;
@group(0) @binding(3) var<uniform> p: Params;
struct Vertex { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vs_main(@builtin(vertex_index) index: u32) -> Vertex {
    let indices = array<u32, 6>(0, 1, 2, 0, 2, 3);
    let positions = array<vec2<f32>, 4>(p.bounds.xy,
        vec2<f32>(p.bounds.z, p.bounds.y), p.bounds.zw, vec2<f32>(p.bounds.x, p.bounds.w));
    let uvs = array<vec2<f32>, 4>(p.uv01.xy, p.uv01.zw, p.uv23.xy, p.uv23.zw);
    let i = indices[index];
    return Vertex(vec4<f32>(positions[i], 0, 1), uvs[i]);
}
fn encode_s(x: f32) -> f32 {
    if x <= 0.0031308 { return 12.92 * x; }
    return 1.055 * pow(max(x, 0.0), 1.0 / 2.4) - 0.055;
}
fn decode_s(x: f32) -> f32 {
    if x <= 0.04045 { return x / 12.92; }
    return pow((x + 0.055) / 1.055, 2.4);
}
fn encode_rgb(x: vec3<f32>) -> vec3<f32> { return vec3<f32>(encode_s(x.r), encode_s(x.g), encode_s(x.b)); }
fn decode_rgb(x: vec3<f32>) -> vec3<f32> { return vec3<f32>(decode_s(x.r), decode_s(x.g), decode_s(x.b)); }
fn output_color(rgb: vec3<f32>, position: vec2<f32>) -> vec4<f32> {
    // Interleaved gradient noise, fixed in screen space. One threshold for
    // all channels keeps gray neutral. Dither in encoded units only at the
    // display boundary, never in the linear scene, histogram or saved edits.
    let phase = fract(dot(floor(position), vec2<f32>(0.06711056, 0.00583715)));
    let noise = (fract(52.9829189 * phase) - 0.5) / 255.0;
    let x = clamp(rgb + vec3<f32>(noise), vec3<f32>(0), vec3<f32>(1));
    // Egui normally uses an Unorm target. Compensate if the surface is sRGB.
    if p.display_info.y > 0.5 { return vec4<f32>(decode_rgb(x), 1); }
    return vec4<f32>(x, 1);
}
fn source_size() -> vec2<i32> {
    if p.packed_source.x > 0. { return vec2<i32>(p.packed_source.xy); }
    return vec2<i32>(textureDimensions(image));
}
fn source_texel(pos: vec2<i32>) -> vec3<f32> {
    var xy = pos;
    if p.packed_source.x > 0. {
        let index = pos.y * i32(p.packed_source.x) + pos.x;
        let width = i32(textureDimensions(image).x);
        xy = vec2<i32>(index % width, index / width);
    }
    return textureLoad(image, xy, 0).rgb;
}
fn sample_raw(uv: vec2<f32>) -> vec3<f32> {
    // Explicit bilinear sampling supports RGBA32Float without requesting the
    // optional FLOAT32_FILTERABLE feature. Clamp exactly at texel edges.
    let size = source_size();
    let q = uv * vec2<f32>(size) - vec2<f32>(0.5);
    let a = vec2<i32>(floor(q));
    let f = fract(q);
    let lo = vec2<i32>(0); let hi = size - vec2<i32>(1);
    let x0 = source_texel(clamp(a, lo, hi));
    let x1 = source_texel(clamp(a + vec2<i32>(1, 0), lo, hi));
    let x2 = source_texel(clamp(a + vec2<i32>(0, 1), lo, hi));
    let x3 = source_texel(clamp(a + vec2<i32>(1), lo, hi));
    return mix(mix(x0, x1, f.x), mix(x2, x3, f.x), f.y);
}
fn sample_image(uv:vec2<f32>)->vec3<f32> {
    if(p.hue_sat_dims.x<1.) {return sample_raw(uv);}
    let size=source_size();let q=uv*vec2<f32>(size)-vec2<f32>(0.5);
    let a=vec2<i32>(floor(q));let f=fract(q);
    var taps:array<vec3<f32>,4>;
    // Keep the tap count in uniforms so the driver does not inline four copies
    // of the nonlinear map at first pipeline compilation.
    for(var i=0u;i<min(u32(p.display_info.w),4u);i++) {
        let offset=vec2<i32>(i32(i&1u),i32(i>>1u));
        taps[i]=hue_sat(source_texel(clamp(a+offset,vec2<i32>(0),size-vec2<i32>(1))));
    }
    return mix(mix(taps[0],taps[1],f.x),mix(taps[2],taps[3],f.x),f.y);
}
fn positive_mod(x: f32, y: f32) -> f32 { return x - y * floor(x / y); }
fn rgb_hsv(x: vec3<f32>) -> vec3<f32> {
    let lo = min(x.r, min(x.g, x.b)); let hi = max(x.r, max(x.g, x.b));
    let d = hi - lo; var h = 0.0;
    if d > 1e-12 {
        if hi == x.r { h = positive_mod((x.g - x.b) / d, 6.0); }
        else if hi == x.g { h = (x.b - x.r) / d + 2.0; }
        else { h = (x.r - x.g) / d + 4.0; }
    }
    var s = 0.0; if hi > 1e-12 { s = d / hi; }
    return vec3<f32>(h, s, hi);
}
fn hsv_rgb(hsv: vec3<f32>) -> vec3<f32> {
    let h = positive_mod(hsv.x, 6.0); let c = hsv.z * hsv.y;
    let x = c * (1.0 - abs(positive_mod(h, 2.0) - 1.0));
    var a: vec3<f32>;
    if h < 1.0 { a = vec3<f32>(c,x,0); } else if h < 2.0 { a = vec3<f32>(x,c,0); }
    else if h < 3.0 { a = vec3<f32>(0,c,x); } else if h < 4.0 { a = vec3<f32>(0,x,c); }
    else if h < 5.0 { a = vec3<f32>(x,0,c); } else { a = vec3<f32>(c,0,x); }
    return a + vec3<f32>(hsv.z - c);
}
fn hsm_cell(h:u32,s:u32,v:u32)->vec3<f32> {
    let dims=vec3<u32>(p.hue_sat_dims.xyz);
    let offset=u32(p.display_info.z)+u32(p.extra_look_dims.x*p.extra_look_dims.y*p.extra_look_dims.z);
    return look_table[offset+(v*dims.x+h)*dims.y+s].rgb;
}
fn hsm_lerp(a:vec3<f32>,b:vec3<f32>,t:f32)->vec3<f32> {return a+(b-a)*t;}
fn hsm_layer(h0:u32,h1:u32,s0:u32,v:u32,fh:f32,fs:f32)->vec3<f32> {
    return hsm_lerp(hsm_lerp(hsm_cell(h0,s0,v),hsm_cell(h1,s0,v),fh),hsm_lerp(hsm_cell(h0,s0+1u,v),hsm_cell(h1,s0+1u,v),fh),fs);
}
// Camera HueSatMap is applied per source texel BEFORE display interpolation.
// It preserves the CPU map's neutral/negative handling and HDR value scale.
fn hue_sat(rgb:vec3<f32>)->vec3<f32> {
    if(p.hue_sat_dims.x<1.) {return rgb;}
    let hi=max(rgb.r,max(rgb.g,rgb.b));let lo=min(rgb.r,min(rgb.g,rgb.b));let delta=hi-lo;
    if(hi<=0. || delta<=1e-12){return rgb;}
    let sat=clamp(delta/hi,0.,1.);if(sat<=1e-7){return rgb;}
    var hue=0.;
    if(hi==rgb.r){hue=(rgb.g-rgb.b)/delta;}else if(hi==rgb.g){hue=(rgb.b-rgb.r)/delta+2.;}else{hue=(rgb.r-rgb.g)/delta+4.;}
    hue=positive_mod(hue*60.,360.);
    let dims=vec3<u32>(p.hue_sat_dims.xyz);let encoded=p.hue_sat_dims.w>0.5 && dims.z>1u;
    var value=hi;if(encoded){value=encode_s(value);}
    let h=hue/360.*f32(dims.x);let h0=u32(floor(h))%dims.x;let h1=(h0+1u)%dims.x;let fh=fract(h);
    let s=clamp(sat,0.,1.)*f32(dims.y-1u);let s0=min(u32(floor(s)),dims.y-2u);let fs=s-f32(s0);
    var entry=hsm_layer(h0,h1,s0,0u,fh,fs);
    if(dims.z>1u){
        let v=clamp(value,0.,1.)*f32(dims.z-1u);let v0=min(u32(floor(v)),dims.z-2u);
        entry=hsm_lerp(hsm_layer(h0,h1,s0,v0,fh,fs),hsm_layer(h0,h1,s0,v0+1u,fh,fs),v-f32(v0));
    }
    hue=positive_mod(hue+entry.x,360.);value*=entry.z;if(encoded){value=decode_s(value);}
    return hsv_rgb(vec3<f32>(hue/60.,clamp(sat*entry.y,0.,1.),value));
}
fn apply_look(rgb: vec3<f32>, info: vec4<f32>, offset: u32) -> vec3<f32> {
    var hsv = rgb_hsv(max(rgb, vec3<f32>(0)));
    let dims = vec3<u32>(info.xyz);
    let encoded = info.w > 0.5 && dims.z > 1u;
    var value = hsv.z; if encoded { value = encode_s(value); }
    let q = vec3<f32>(hsv.x * f32(dims.x) / 6.0,
        clamp(hsv.y,0.0,1.0) * f32(dims.y-1u), clamp(value,0.0,1.0) * f32(dims.z-1u));
    let a = vec3<u32>(floor(q));
    let b = vec3<u32>((a.x+1u)%dims.x, min(a.y+1u,dims.y-1u), min(a.z+1u,dims.z-1u));
    let f = fract(q); var entry = vec3<f32>(0);
    for (var v=0u; v<2u; v++) { for (var h=0u; h<2u; h++) { for (var s=0u; s<2u; s++) {
        let i = vec3<u32>(select(a.x%dims.x,b.x,h==1u),select(a.y,b.y,s==1u),select(a.z,b.z,v==1u));
        let w = select(1.0-f.x,f.x,h==1u)*select(1.0-f.y,f.y,s==1u)*select(1.0-f.z,f.z,v==1u);
        entry += look_table[offset+(i.z*dims.x+i.x)*dims.y+i.y].rgb * w;
    } } }
    hsv.x = positive_mod(hsv.x + entry.x / 60.0, 6.0);
    hsv.y = clamp(hsv.y * entry.y,0.0,1.0);
    if encoded { hsv.z = decode_s(max(value*entry.z,0.0)); }
    else { hsv.z = max(value*entry.z,0.0); }
    return hsv_rgb(hsv);
}
fn curve_value(input: f32) -> f32 {
    // Compose both range-endpoint mappings before the one RGB interpolation.
    var value=input;
    if p.chroma.w>0.0 && value>0.5 {
        let above=value-0.5;
        value=0.5+above/(1.0+p.chroma.w*above);
    }
    let x = clamp(value, 0.0, 1.0);
    let n = u32(p.display_info.x); let q = clamp(x,0.0,1.0)*f32(n-1u);
    let i = min(u32(q),n-1u); let j = min(i+1u,n-1u);
    return mix(curve[i],curve[j],fract(q));
}
// Same channel shoulder as raw_preview::boost_channel and the histogram.
fn boost_channel(v: f32, y: f32, gain: f32) -> f32 {
    let delta = (v - y) * (gain - 1.0);
    let room = select(v, 1.0 - v, delta > 0.0);
    let excess = abs(delta) - 0.75 * room;
    if gain <= 1.0 || room <= 0.0 || excess <= 0.0 { return v + delta; }
    let knee = 0.25 * room;
    return v + sign(delta) * (room - knee * knee / (knee + excess));
}
// The guide is used for coordinates only. Use sensor UVs here, after egui's
// crop and orientation, so the radial centre never follows a pan or a crop.
fn sensor_uv(uv: vec2<f32>) -> vec2<f32> {
    let size = vec2<f32>(source_size());
    let r = (uv - 0.5) * size;
    let u = 4. * dot(r,r) / dot(size,size);
    let shift = p.cull.x + u * (p.cull.y + u * p.cull.z);
    return uv + (uv - 0.5) * shift;
}

// Catmull-Rom reconstruction for subpixel detail at native zoom.
fn cubic_weight(t: f32) -> f32 {
    let a = abs(t);
    if a < 1. { return (1.5*a - 2.5)*a*a + 1.; }
    let b = max(0.,2.-a);
    return -0.5 * (a-1.) * b*b;
}

fn cull_sample(uv: vec2<f32>, footprint: f32) -> vec3<f32> {
    let size = source_size();
    let pos = uv * vec2<f32>(size) - 0.5;
    let center = vec2<i32>(round(pos));
    let weights = vec3<f32>(0.2880402,0.7118741,0.0000857);
    let step = max(1., footprint / 4.);
    let span = max(1.,footprint);
    var inner = vec4<f32>(0.);
    var cubic = 0.;
    var coverage = 0.;
    var stats = vec3<f32>(0.);
    // Integrate the screen pixel's footprint when fitting. At 1:1 keep the
    // original subpixel sample and use neighbours only for the detail mask.
    for (var j = -2; j <= 2; j++) {
        for (var i = -2; i <= 2; i++) {
            let offset = vec2<f32>(f32(i), f32(j));
            let xy = center + vec2<i32>(round(offset * step));
            let value = source_texel(clamp(xy,vec2<i32>(0),size-1));
            let d = vec2<f32>(xy) - pos;
            let y = sqrt(max(0.,dot(value,weights)));
            let weight = exp2(-0.42 * dot(d,d) / (step*step));
            stats += vec3<f32>(y,y*y,1.) * weight;
            let overlap = clamp((vec2<f32>(0.5 * span) - abs(d)) / step + 0.5,
                                vec2<f32>(0.),vec2<f32>(1.));
            let area = overlap.x * overlap.y;
            if area > 0. {
                inner += vec4<f32>(hue_sat(value),y) * area;
                coverage += area;
            }
            cubic += y * cubic_weight(d.x) * cubic_weight(d.y);
        }
    }
    inner /= max(coverage,0.001);
    // Measure the high pass on the same side of the nonlinear HueSatMap
    // as the local mean. A uniform colored surface must remain unchanged.
    let y = inner.a;
    let mean = stats.x / stats.z;
    let variance = max(0.,stats.y / stats.z - mean*mean);
    // Only sharpen real contrast. The lower bound keeps a nearly noiseless
    // image from amplifying tiny gradients. Limit halos and near-black gain.
    let noise = max(0.0015,p.cull.w);
    let detail = smoothstep(1.1,2.45,sqrt(variance)/noise);
    let native = 1. - smoothstep(1.,1.8,span);
    var surround = mean;
    if span > 1. {
        // At fit zoom, use a wider support than the integrated display pixel.
        var outer = 0.;
        // Sampling just the centres of adjacent pixels aliases periodic
        // subjects (feathers, blinds) back into the sharpening signal.
        for (var i = 0; i < 16; i++) {
            let dir = vec2<f32>(f32(i%4),f32(i/4)) - 1.5;
            let xy = vec2<i32>(floor(pos + 0.5 + 0.5 * span * dir));
            let value = source_texel(clamp(xy,vec2<i32>(0),size-1));
            outer += sqrt(max(0.,dot(value,weights)));
        }
        surround = mix(mean,outer/16.,smoothstep(1.,3.5,span));
    }
    let sharp = (y-surround) * mix(0.55,1.0,native) + (cubic-y)*native;
    let change = clamp(mix(0.92*(surround-y),sharp,detail),-0.033,0.033);
    let ratio = clamp(1. + change / max(y,0.012),0.6,1.6);
    return inner.rgb * (ratio*ratio);
}

@fragment fn fs_scene(in: Vertex) -> @location(0) vec4<f32> {
    let uv = sensor_uv(in.uv);
    let pixel = uv * vec2<f32>(source_size());
    let footprint = max(length(dpdx(pixel)),length(dpdy(pixel)));
    var source: vec3<f32>;
    if p.cull.w > 0. { source = cull_sample(uv,footprint); }
    else { source = sample_image(in.uv); }
    // Consume the derivatives before clipping. An early return can cause
    // optimized DX12 shaders to lose the footprint at the viewport edge.
    // Both samplers clamp their texel reads, including for cropped corners.
    if any(in.uv < vec2<f32>(0)) || any(in.uv > vec2<f32>(1)) { return vec4<f32>(0,0,0,1); }
    var x = max(source * p.wb_gain.w * p.wb_gain.xyz, vec3<f32>(0));
    let weights = vec3<f32>(0.2880402,0.7118741,0.0000857);
    var y = dot(x,weights);
    if p.tone.x != 0.0 && y > 1e-9 { let n = 0.18*pow(y/0.18,exp2(p.tone.x*0.8)); x *= n/y; y=n; }
    let z=y/(y+0.18);
    let shift=p.tone.z*pow(1.0-z,2.0)*1.5+p.tone.y*z*z*1.5+p.tone.w*pow(z,4.0)+p.chroma.x*pow(1.0-z,4.0);
    x=apply_look(x*exp2(shift),p.look_dims,0u);
    x=apply_look(x,p.extra_look_dims,u32(p.display_info.z));
    let lo=min(x.r,min(x.g,x.b)); let hi=max(x.r,max(x.g,x.b));
    let low=curve_value(lo); let high=curve_value(hi);
    if hi-lo>1e-9 { x=vec3<f32>(low)+(x-vec3<f32>(lo))*(high-low)/(hi-lo); } else { x=vec3<f32>(high); }
    y=dot(x,weights); var sat=0.0; if high>1e-9 { sat=(high-low)/high; }
    let gain=max(0.0,1.0+p.chroma.y*(1.0-sat))*max(0.0,1.0+p.chroma.z);
    x=vec3<f32>(dot(x,vec3<f32>(2.034075,-0.727334,-0.306741)),
        dot(x,vec3<f32>(-0.228813,1.231730,-0.002917)),dot(x,vec3<f32>(-0.008570,-0.153287,1.161857)));
    x = vec3<f32>(boost_channel(x.r,y,gain),boost_channel(x.g,y,gain),boost_channel(x.b,y,gain));
    return output_color(encode_rgb(clamp(x,vec3<f32>(0),vec3<f32>(1))), in.position.xy);
}
@fragment fn fs_jpeg(in: Vertex) -> @location(0) vec4<f32> {
    if any(in.uv < vec2<f32>(0)) || any(in.uv > vec2<f32>(1)) { return vec4<f32>(0,0,0,1); }
    let linear=clamp(decode_rgb(sample_raw(in.uv))*p.wb_gain.w*p.wb_gain.xyz,vec3<f32>(0),vec3<f32>(1));
    var x=encode_rgb(linear); var y=dot(x,vec3<f32>(0.2126,0.7152,0.0722));
    let lift=p.tone.z*pow(1.0-y,2.0)*0.35+p.tone.y*y*y*0.35+p.tone.w*pow(y,4.0)*0.25+p.chroma.x*pow(1.0-y,4.0)*0.25;
    x=clamp((x-vec3<f32>(0.5))*(1.0+p.tone.x*0.8)+vec3<f32>(0.5+lift),vec3<f32>(0),vec3<f32>(1));
    y=dot(x,vec3<f32>(0.2126,0.7152,0.0722));
    let sat=max(x.r,max(x.g,x.b))-min(x.r,min(x.g,x.b));
    let gain=max(0.0,1.0+p.chroma.y*(1.0-sat))*max(0.0,1.0+p.chroma.z);
    return output_color(clamp(vec3<f32>(y)+(x-vec3<f32>(y))*gain,vec3<f32>(0),vec3<f32>(1)), in.position.xy);
}

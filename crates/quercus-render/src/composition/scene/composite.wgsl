// One invocation owns a canvas pixel. Dispatch order is paint order.
struct Params {
    dims: vec4<u32>,
    x: vec4<f32>,
    y: vec4<f32>,
    flags: vec4<u32>,
}
@group(0) @binding(0) var<storage, read> source: array<vec4<f32>>;
@group(0) @binding(1) var<storage, read_write> canvas: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> matte: array<vec4<f32>>;
@group(0) @binding(3) var<uniform> p: Params;

fn adjust(c: vec4<f32>) -> vec4<f32> {
    let saturation=bitcast<f32>(p.flags.w);
    if saturation==1.0 && p.y.w==1.0 {return c;}
    let y=dot(c.rgb,vec3<f32>(0.27222872,0.67408177,0.05368952));
    let rgb=mix(vec3<f32>(y),c.rgb,saturation)*p.y.w;
    return vec4<f32>(rgb,c.a);
}
fn texel(pos: vec2<u32>) -> vec4<f32> {
    let xy = min(pos, p.dims.zw - vec2<u32>(1));
    let c = adjust(source[xy.y*p.dims.z+xy.x]);
    return vec4<f32>(c.rgb*c.a, c.a);
}
fn sample_rgba(uv: vec2<f32>) -> vec4<f32> {
    if (p.flags.x & 1u) != 0u { return adjust(source[0]); }
    let pos = max(uv-vec2<f32>(0.5), vec2<f32>(0.0));
    let ij = vec2<u32>(pos);
    let f = fract(pos);
    let top = mix(texel(ij),texel(ij+vec2<u32>(1,0)),f.x);
    let bottom = mix(texel(ij+vec2<u32>(0,1)),texel(ij+vec2<u32>(1,1)),f.x);
    let c = mix(top,bottom,f.y);
    return vec4<f32>(c.rgb/max(c.a,1e-10),c.a);
}
fn lum(c:vec3f)->f32{return dot(c,vec3f(0.27222872,0.67408177,0.05368952));}
fn low(c:vec3f)->f32{return min(min(c.x,c.y),c.z);}
fn high(c:vec3f)->f32{return max(max(c.x,c.y),c.z);}
fn set_lum(c:vec3f,l:f32)->vec3f{
    var v=c+vec3f(l-lum(c));
    if low(v)<0.0 {v=vec3f(l)+(v-vec3f(l))*l/max(1e-7,l-low(v));}
    if high(v)>1.0 {v=vec3f(l)+(v-vec3f(l))*(1.0-l)/max(1e-7,high(v)-l);}
    return v;
}
fn set_sat(c:vec3f,s:vec3f)->vec3f{
    return (c-vec3f(low(c)))*(high(s)-low(s))/max(1e-7,high(c)-low(c));
}
fn burn(d:vec3f,s:vec3f)->vec3f{return max(vec3f(0),1.0-(1.0-d)/max(s,vec3f(1e-7)));}
fn dodge(d:vec3f,s:vec3f)->vec3f{return min(vec3f(1),d/max(1.0-s,vec3f(1e-7)));}
fn hard(d:vec3f,s:vec3f)->vec3f{return select(2.0*d*s,1.0-2.0*(1.0-d)*(1.0-s),s>vec3f(0.5));}
fn blend(mode:u32,d:vec3f,s:vec3f)->vec3f{
    switch mode {
        case 1u:{return s*d;}
        case 2u:{return s+d-s*d;}
        case 3u,10u:{return s+d;}
        case 4u:{return min(d,s);}
        case 5u:{return select(burn(d,s),vec3f(1),d>=vec3f(1));}
        case 6u:{return d+s-1.0;}
        case 7u:{return select(d,s,lum(s)<lum(d));}
        case 8u:{return max(d,s);}
        case 9u:{return select(dodge(d,s),vec3f(0),d<=vec3f(0));}
        case 11u:{return select(d,s,lum(s)>lum(d));}
        case 12u:{return hard(s,d);}
        case 13u:{
            let g=select(((16.0*d-12.0)*d+4.0)*d,sqrt(max(d,vec3f(0))),d>vec3f(0.25));
            return d+(2.0*s-1.0)*select(d*(1.0-d),g-d,s>vec3f(0.5));
        }
        case 14u:{return hard(d,s);}
        case 15u:{return d+2.0*s-1.0;}
        case 16u:{return select(burn(d,2.0*s),dodge(d,2.0*s-1.0),s>vec3f(0.5));}
        case 17u:{return select(min(d,2.0*s),max(d,2.0*s-1.0),s>vec3f(0.5));}
        case 18u:{return step(vec3f(1),d+s);}
        case 19u,31u:{return abs(d-s);}
        case 20u:{return d+s-2.0*d*s;}
        case 21u:{return d-s;}
        case 22u:{return d/max(s,vec3f(1e-6));}
        case 23u:{return set_lum(set_sat(s,d),lum(d));}
        case 24u:{return set_lum(set_sat(d,s),lum(d));}
        case 25u:{return set_lum(s,lum(d));}
        case 26u:{return set_lum(d,lum(s));}
        case 29u:{return select(burn(d,s),vec3f(0),s<=vec3f(0));}
        case 30u:{return select(dodge(d,s),vec3f(1),s>=vec3f(1));}
        default:{return s;}
    }
}
@compute @workgroup_size(8,8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy>=p.dims.xy) {return;}
    let xy=vec3<f32>(vec2<f32>(id.xy)+0.5,1.0);
    let uv=vec2<f32>(dot(p.x.xyz,xy),dot(p.y.xyz,xy));
    let mode=p.flags.y&255u;
    let idx=id.y*p.dims.x+id.x;
    if any(uv<vec2<f32>(0.0)) || any(uv>=vec2<f32>(p.dims.zw)){
        if mode==32u || mode==33u {canvas[idx]=vec4f(0);}
        return;
    }
    var coverage=p.x.w;
    if p.flags.z!=0u {
        let m=matte[idx];
        var factor=m.a;
        if p.flags.z>=3u {factor*=dot(m.rgb,vec3<f32>(0.27222872,0.67408177,0.05368952));}
        factor=clamp(factor,0.0,1.0);
        if (p.flags.z&1u)==0u {factor=1.0-factor;}
        coverage*=factor;
    }
    let s=sample_rgba(uv);
    var a=s.a*coverage;
    let d=canvas[idx];
    if p.flags.y==512u {
        let weight=a+d.a;
        canvas[idx]=vec4f((a*s.rgb+d.a*d.rgb)/max(weight,1e-10),weight);
        return;
    }
    if mode>=32u && mode<=35u {
        let m=a*select(1.0,clamp(lum(s.rgb),0.0,1.0),(mode&1u)!=0u);
        canvas[idx]=vec4f(d.rgb,d.a*select(m,1.0-m,mode>=34u));
        return;
    }
    if a<=0.0{return;}
    if mode==27u || mode==28u {
        var seed=idx+select(0u,p.flags.x>>1u,mode==28u);
        seed=(seed^(seed>>16u))*0x7feb352du;
        seed=(seed^(seed>>15u))*0x846ca68bu;
        if f32(seed^(seed>>16u))/4294967296.0>=a{return;}
        a=1.0;
    }
    let color=blend(mode,d.rgb,s.rgb);
    if (p.flags.y&256u)!=0u {
        canvas[idx]=vec4f(mix(d.rgb,color,clamp(a/max(d.a,1e-8),0.0,1.0)),d.a);
        return;
    }
    let alpha=a+d.a*(1.0-a);
    var rgb=(a*mix(s.rgb,color,d.a)+(1.0-a)*d.a*d.rgb)/alpha;
    if mode==31u {rgb=abs(a*s.rgb-d.a*d.rgb)/alpha;}
    if mode==36u {
        let sum=min(1.0,a+d.a);
        canvas[idx]=vec4f((a*s.rgb+(sum-a)*d.rgb)/sum,sum);
        return;
    }
    if mode==37u {rgb=(s.rgb*coverage+(1.0-a)*d.a*d.rgb)/alpha;}
    canvas[idx]=vec4f(rgb,alpha);
}

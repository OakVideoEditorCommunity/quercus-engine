// The scene canvas is tightly packed straight ACEScg RGBA F32. Native shader jobs
// exchange float textures. Both conversions stay on the shared device.
@group(0) @binding(0) var<storage,read_write> pixels: array<vec4<f32>>;
@group(0) @binding(1) var src: texture_2d<f32>;
@group(0) @binding(2) var dst: texture_storage_2d<rgba32float,write>;

@compute @workgroup_size(8,8)
fn pack(@builtin(global_invocation_id) pos: vec3<u32>) {
    let size=textureDimensions(src);
    if all(pos.xy<size) {
        pixels[pos.y*size.x+pos.x]=textureLoad(src,pos.xy,0);
    }
}
@compute @workgroup_size(8,8)
fn unpack(@builtin(global_invocation_id) pos: vec3<u32>) {
    let size=textureDimensions(dst);
    if all(pos.xy<size) {
        textureStore(dst,pos.xy,pixels[pos.y*size.x+pos.x]);
    }
}

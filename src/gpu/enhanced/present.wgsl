// Fills the frontend's image with a part of the picture.

// The first column that shows, and how many rows the target has.
var<immediate> start: vec4u;

@group(0) @binding(0) var image: texture_2d<f32>;

// One triangle that covers the whole target.
@vertex
fn corner(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(f32(i & 1u) * 4.0 - 1.0, f32(i >> 1u) * 4.0 - 1.0, 0.0, 1.0);
}

fn pixel(x: i32, y: i32) -> vec4f {
    return vec4f(textureLoad(image, vec2i(i32(start.x) + x, y), 0).rgb, 1.0);
}

@fragment
fn present(@builtin(position) at: vec4f) -> @location(0) vec4f {
    return pixel(i32(at.x), i32(at.y));
}

// The same for OpenGL ES, where the target's first row is at the bottom.
@fragment
fn present_flipped(@builtin(position) at: vec4f) -> @location(0) vec4f {
    return pixel(i32(at.x), i32(start.y) - 1 - i32(at.y));
}

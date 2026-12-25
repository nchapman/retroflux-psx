// Scaled VRAM, one pixel per word. Each invocation owns one pixel and applies
// its tile's primitives in order, so no result depends on scheduling. All
// arithmetic is on integers and matches software.rs bit for bit.
override SHIFT: u32;

struct Prim {
    bounds: vec4i,
    edges: array<vec2i, 3>,
    flags: u32,
    mode: u32,
    window: u32,
    palette: u32,
    // R, G, B, U, V as base, dx, dy. A copy keeps its source here instead.
    attr: array<u32, 15>,
    // Of 2/Z, (2U+1)/Z and (2V+1)/Z, as dx, dy.
    slopes: array<i32, 6>,
    limits: u32,
}

// One primitive in one tile, with its edges and planes at the tile's corner.
struct Link {
    prim: u32,
    next: u32,
    edges: array<i32, 3>,
    planes: array<i32, 3>,
}

// Keep in step with `flag` and `kind` in hardware.rs.
const KIND: u32 = 3u;
const TEXTURED: u32 = 1u;
const SEED: u32 = 2u;
const COPY: u32 = 3u;
const RAW: u32 = 1u << 2u;
const SKIP: u32 = 1u << 3u;
const NATIVE_COLOR: u32 = 1u << 5u;
const NATIVE_UV: u32 = 1u << 6u;
const BLEND: u32 = 1u << 7u;
const DITHER: u32 = 1u << 10u;
const FORCE: u32 = 1u << 11u;
const CHECK: u32 = 1u << 12u;
const PERSPECTIVE: u32 = 1u << 13u;

const NONE: u32 = 0xffffffffu;
const TILE: u32 = 32u;

// Where this work starts in each buffer that uploads share, in elements. See
// each entry point.
var<immediate> start: vec4u;

@group(0) @binding(0) var<storage, read_write> surface: array<u32>;
@group(0) @binding(1) var<storage, read> vram: array<u32>;
@group(0) @binding(2) var<storage, read> prims: array<Prim>;
@group(0) @binding(3) var<storage, read> links: array<Link>;
@group(0) @binding(4) var<storage, read> tiles: array<vec2u>;
@group(0) @binding(5) var<storage, read> palettes: array<u32>;
@group(0) @binding(6) var<storage, read> scratch: array<u32>;

fn native_pixel(index: u32) -> u32 {
    return (vram[index >> 1u] >> (16u * (index & 1u))) & 0xffffu;
}

fn shade(prim: u32, i: u32, p: vec2u) -> u32 {
    let base = prims[prim].attr[3u * i];
    let dx = prims[prim].attr[3u * i + 1u];
    let dy = prims[prim].attr[3u * i + 2u];
    return (base + dx * p.x + dy * p.y) >> 24u;
}

fn window(value: u32, bits: u32) -> u32 {
    let mask = (bits & 31u) << 3u;
    return (value & 255u & ~mask) | ((bits >> 7u) & mask);
}

fn texel(prim: u32, uv: vec2u) -> u32 {
    let mode = prims[prim].mode;
    let depth = (prims[prim].flags >> 14u) & 3u;
    let u = window(uv.x, prims[prim].window);
    let v = window(uv.y, prims[prim].window >> 5u);
    let x = ((mode & 15u) * 64u + (u >> (2u - depth))) & 1023u;
    let word = native_pixel(((mode & 16u) * 16u + v) * 1024u + x);
    if depth == 2u {
        return word;
    }
    var index = (word >> ((u & 3u) * 4u)) & 15u;
    if depth == 1u {
        index = (word >> ((u & 1u) * 8u)) & 255u;
    }
    let entry = prims[prim].palette + index;
    return (palettes[start.w + (entry >> 1u)] >> (16u * (entry & 1u))) & 0xffffu;
}

fn corrected(prim: u32, link: u32, d: vec2i) -> vec2u {
    var value: array<i32, 3>;
    for (var i = 0u; i < 3u; i++) {
        value[i] = links[link].planes[i]
            + prims[prim].slopes[2u * i] * d.x
            + prims[prim].slopes[2u * i + 1u] * d.y;
    }
    let weight = max(value[0], 1);
    let uv = max(vec2i(value[1], value[2]), vec2i(0)) / weight;
    let limits = vec4i(unpack4xU8(prims[prim].limits));
    return vec2u(clamp(uv, limits.xy, limits.zw));
}

fn dither(flags: u32, native: vec2u) -> i32 {
    if (flags & DITHER) == 0u {
        return 0;
    }
    const MATRIX = array<i32, 16>(-4, 0, -3, 1, 2, -2, 3, -1, -3, 1, -4, 0, 3, -1, 2, -2);
    return MATRIX[(native.y & 3u) * 4u + (native.x & 3u)];
}

fn pack(rgb: vec3i, offset: i32) -> u32 {
    let c = vec3u(clamp((rgb + offset) >> vec3u(3u), vec3i(0), vec3i(31)));
    return c.x | (c.y << 5u) | (c.z << 10u);
}

fn unpack(pixel: u32) -> vec3i {
    return vec3i((vec3u(pixel) >> vec3u(0u, 5u, 10u)) & vec3u(31u));
}

fn blend(back: u32, fore: u32, mode: u32) -> u32 {
    let b = unpack(back);
    let f = unpack(fore);
    var c: vec3i;
    switch mode {
        case 0u: { c = (b + f) >> vec3u(1u); }
        case 1u: { c = min(b + f, vec3i(31)); }
        case 2u: { c = max(b - f, vec3i(0)); }
        default: { c = min(b + (f >> vec3u(2u)), vec3i(31)); }
    }
    let rgb = vec3u(c);
    return (fore & 0x8000u) | rgb.x | (rgb.y << 5u) | (rgb.z << 10u);
}

fn covered(prim: u32, link: u32, p: vec2i, d: vec2i) -> bool {
    let bounds = prims[prim].bounds;
    if any(p < bounds.xy) || any(p >= bounds.zw) {
        return false;
    }
    for (var i = 0u; i < 3u; i++) {
        let edge = prims[prim].edges[i];
        if links[link].edges[i] + edge.x * d.x + edge.y * d.y < 0 {
            return false;
        }
    }
    return true;
}

fn apply(prim: u32, link: u32, old: u32, p: vec2u, d: vec2i) -> u32 {
    let flags = prims[prim].flags;
    let native = p >> vec2u(SHIFT);
    let kind = flags & KIND;
    if kind == SEED {
        return native_pixel(native.y * 1024u + native.x);
    }
    if (flags & CHECK) != 0u && (old & 0x8000u) != 0u {
        return old;
    }
    if (flags & SKIP) != 0u && (native.y & 1u) == ((flags >> 4u) & 1u) {
        return old;
    }
    let force = select(0u, 0x8000u, (flags & FORCE) != 0u);
    if kind == COPY {
        let origin = p - vec2u(prims[prim].attr[1], prims[prim].attr[2]);
        return scratch[prims[prim].attr[0] + origin.y * prims[prim].attr[3] + origin.x] | force;
    }
    var texture = 0x8000u;
    if kind == TEXTURED {
        var uv: vec2u;
        if (flags & PERSPECTIVE) != 0u {
            uv = corrected(prim, link, d);
        } else {
            let at = select(p, native, (flags & NATIVE_UV) != 0u);
            uv = vec2u(shade(prim, 3u, at), shade(prim, 4u, at));
        }
        texture = texel(prim, uv);
        if texture == 0u {
            return old;
        }
    }
    var pixel = texture;
    if (flags & RAW) == 0u {
        let at = select(p, native, (flags & NATIVE_COLOR) != 0u);
        var rgb = vec3i(vec3u(
            shade(prim, 0u, at),
            shade(prim, 1u, at),
            shade(prim, 2u, at),
        ));
        var high = 0u;
        if kind == TEXTURED {
            rgb = (unpack(texture) * rgb) >> vec3u(4u);
            high = texture & 0x8000u;
        }
        pixel = pack(rgb, dither(flags, native)) | high;
    }
    if (flags & BLEND) != 0u && (texture & 0x8000u) != 0u {
        pixel = blend(old, pixel, (flags >> 8u) & 3u);
    }
    return pixel | force;
}

// Workgroup x is an 8x8 block of a tile, y an entry of the tile list. Starts
// are those of primitives, links, tiles and palettes.
@compute @workgroup_size(8, 8)
fn draw(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_id) local: vec3u) {
    let d = vec2u(group.x % 4u, group.x / 4u) * 8u + local.xy;
    let tile = tiles[start.z + group.y];
    let columns = (1024u << SHIFT) / TILE;
    let p = vec2u(tile.x % columns, tile.x / columns) * TILE + d;
    let index = p.y * (1024u << SHIFT) + p.x;
    let before = surface[index];
    var pixel = before;
    var next = tile.y;
    while next != NONE {
        let link = start.y + next;
        next = links[link].next;
        let prim = start.x + links[link].prim;
        if covered(prim, link, vec2i(p), vec2i(d)) {
            pixel = apply(prim, link, pixel, p, vec2i(d));
        }
    }
    if pixel != before {
        surface[index] = pixel;
    }
}

// Native x and y in VRAM, offset in `kept`, and scaled width.
@group(0) @binding(7) var<storage, read> lines: array<vec4u>;
@group(0) @binding(8) var<storage, read_write> kept: array<u32>;

// Keep lines that are about to be copied. Row y counts all lines' scaled rows.
// They start at x.
@compute @workgroup_size(64)
fn keep(@builtin(global_invocation_id) id: vec3u) {
    let line = lines[start.x + (id.y >> SHIFT)];
    if id.x >= line.w {
        return;
    }
    let sub = id.y & ((1u << SHIFT) - 1u);
    let stride = 1024u << SHIFT;
    let x = ((line.x << SHIFT) + id.x) & (stride - 1u);
    kept[line.z + sub * line.w + id.x] = surface[((line.y << SHIFT) + sub) * stride + x];
}

// In native pixels. `x` is an offset if the source is video.
struct Shown {
    source: u32,
    x: u32,
    y: u32,
    row: u32,
    width: u32,
    start: u32,
    end: u32,
    unused: u32,
}

// Keep in step with `show` in hardware.rs.
const FROM_VRAM: u32 = 1u;
const FROM_VIDEO: u32 = 2u;
// Columns of the display's surface.
const STRIDE: u32 = 700u;

@group(0) @binding(9) var<storage, read> shown: array<Shown>;
@group(0) @binding(10) var<storage, read_write> woven: array<u32>;
@group(0) @binding(11) var<storage, read> video: array<u32>;

// Display lines, with black borders. Row y counts all lines' scaled rows.
// They start at x, and their video at y.
@compute @workgroup_size(64)
fn show(@builtin(global_invocation_id) id: vec3u) {
    let line = shown[start.x + (id.y >> SHIFT)];
    if id.x >= line.width << SHIFT {
        return;
    }
    let sub = id.y & ((1u << SHIFT) - 1u);
    let column = id.x >> SHIFT;
    var color = 0u;
    if column >= line.start && column < line.end {
        if line.source == FROM_VRAM {
            let stride = 1024u << SHIFT;
            let x = (((line.x - line.start) << SHIFT) + id.x) & (stride - 1u);
            let p = surface[((line.y << SHIFT) + sub) * stride + x];
            color = ((p & 31u) << 19u) | ((p & 0x3e0u) << 6u) | ((p & 0x7c00u) >> 7u);
        } else if line.source == FROM_VIDEO {
            color = video[start.y + line.x + column - line.start];
        }
    }
    woven[((line.row << SHIFT) + sub) * (STRIDE << SHIFT) + id.x] = color;
}

@group(0) @binding(0) var<storage, read> picture: array<u32>;

// One triangle that covers the whole target.
@vertex
fn corner(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(f32(i & 1u) * 4.0 - 1.0, f32(i >> 1u) * 4.0 - 1.0, 0.0, 1.0);
}

// The picture starts at x and has y columns, some of them hidden.
@fragment
fn present(@builtin(position) at: vec4f) -> @location(0) vec4f {
    let p = vec2u(at.xy);
    let color = picture[p.y * start.y + start.x + p.x];
    let rgb = (vec3u(color) >> vec3u(16u, 8u, 0u)) & vec3u(255u);
    return vec4f(vec3f(rgb) / 255.0, 1.0);
}

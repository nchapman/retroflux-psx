// Draws what scene.rs has recorded, on OpenGL ES 3.0 and Vulkan 1.0. gles.rs
// and build.rs put the version and definitions in front, see passes.rs. Keep in
// step with `style` in scene.rs.
//
// Colors are worked out in units of the console's 5-bit channels.

#ifndef VERTEX
precision mediump float;
precision mediump int;
#endif

#ifdef VULKAN
#define LINK(n) layout(location = n)
layout(push_constant) uniform Start {
    vec2 to_clip;
    ivec2 skip;
    float dither_scale;
};
layout(set = 0, binding = 0) uniform texture2DArray pages_texture;
layout(set = 0, binding = 1) uniform texture2D image_texture;
layout(set = 0, binding = 2) uniform texture2D dither_texture;
layout(set = 0, binding = 3) uniform sampler nearest;
#define pages sampler2DArray(pages_texture, nearest)
#define image sampler2D(image_texture, nearest)
#define dither sampler2D(dither_texture, nearest)
#else
#define LINK(n)
// Twice the reciprocal size of the image that this draws to.
uniform highp vec2 to_clip;
// Scaled rows per native one, and the parity of those to leave alone.
uniform highp ivec2 skip;
uniform highp float dither_scale;
uniform mediump sampler2DArray pages;
uniform mediump sampler2D image;
uniform mediump sampler2D dither;
#endif

#ifdef VERTEX

layout(location = 0) in highp vec3 at;
layout(location = 1) in highp vec2 uv;
layout(location = 2) in highp vec4 color;
layout(location = 3) in highp uvec2 what;

// Position in a page and its layer, or pixels of another image.
LINK(0) out highp vec3 texel;
// Whether the texel's mask counts, and a mask to set.
LINK(1) flat out mediump vec2 mask;
#ifndef IMAGE
// Times depth, since only positions are to follow that.
LINK(2) out highp vec3 light;
// How much of a blended texel to add, what rounds that down, its alpha, and
// whether to subtract it instead.
LINK(3) flat out mediump vec4 blended;
#endif

void main() {
    highp uint style = what.y;
    gl_Position = vec4((at.xy * to_clip - 1.0) * at.z, 0.0, at.z);
#ifdef IMAGE
    texel = vec3(uv, float(style & 1u));
    mask = vec2(1.0, float(style >> 2 & 1u));
#else
    texel = vec3(uv / 256.0, float(what.x));
    highp uint scale = style & 3u;
    light = scale == 0u ? color.rgb * (255.0 / 128.0)
          : scale == 1u ? vec3(1.0)
          : color.rgb * (255.0 / 248.0);
    light *= at.z;
    bool textured = scale != 2u;
    mask = vec2(float(textured), float(style >> 2 & 1u));
    // Halves lose their fraction once added to what is below.
    // Alpha is also the weight of that, since some GPUs keep a constant one in
    // too few bits. It must be more than half to set the mask.
    highp uint mode = style >> 5;
    blended = mode == 0u ? vec4(0.5, 0.2, 128.0 / 255.0, 0.0)
            : mode == 3u ? vec4(0.25, 0.0, 1.0, 0.0)
            : vec4(1.0, 0.0, 1.0, float(mode == 2u));
#endif
}

#else

layout(location = 0) out vec4 color;

#ifdef IMAGE

LINK(0) in highp vec3 texel;
LINK(1) flat in mediump vec2 mask;

void main() {
    vec4 pixel = texelFetch(image, ivec2(texel.xy), 0);
#if defined(VIDEO)
    color = vec4(pixel.bgr * step(0.5, texel.z), 1.0);
#elif defined(SURFACE)
    // The display leaves the low three bits of each channel at zero.
    vec3 rgb = floor(pixel.rgb * 31.0 + 0.5) * (8.0 / 255.0);
    color = vec4(rgb * step(0.5, texel.z), 1.0);
#else
    color = vec4(pixel.rgb, max(pixel.a, mask.y));
#endif
}

#else

LINK(0) in highp vec3 texel;
LINK(1) flat in mediump vec2 mask;
LINK(2) in highp vec3 light;
LINK(3) flat in mediump vec4 blended;

void main() {
#ifdef SKIP
    if ((int(gl_FragCoord.y) / skip.x & 1) == skip.y) {
        discard;
    }
#endif
    vec4 sampled = texture(pages, texel);
#ifndef SOLID
    if (dot(sampled, vec4(1.0)) == 0.0) {
        discard;
    }
#endif
#ifdef OPAQUE_PART
    if (sampled.a > 0.5) {
        discard;
    }
#endif
#if defined(BLENDED) && !defined(SOLID)
    if (sampled.a < 0.5) {
        discard;
    }
#endif
    // Drivers may keep 5 bits as 8, which are not exact multiples.
    highp vec3 rgb = floor(sampled.rgb * 31.0 + 0.5) * (light * gl_FragCoord.w);
#ifdef DITHER
    // From -4 to 3 eighths.
    rgb += texture(dither, gl_FragCoord.xy * dither_scale).r * (255.0 / 8.0) - 0.5;
#endif
    // The console drops fractions. Those are no finer than 128ths, so stay
    // clear of rounding errors by half of one.
    rgb = clamp(floor(rgb + 1.0 / 256.0), 0.0, 31.0);
#if defined(MIXED) || defined(BLENDED) || defined(CAREFUL)
    vec3 above = rgb * blended.x - blended.y;
    if (blended.x == 0.25) {
        above = floor(above);
    }
    above *= 1.0 / 31.0;
#endif
    rgb *= 1.0 / 31.0;
#if defined(MIXED)
    color = sampled.a > 0.5
        ? vec4(above, blended.z)
        : vec4(rgb, 0.0);
#elif defined(BLENDED)
    float masked = max(mask.x, mask.y);
    // Below half, the weight leaves the mask clear. It also rounds down what
    // black covers, from which there is nothing to subtract.
    color = vec4(above,
        blended.x == 0.5 ? mix(126.0 / 255.0, blended.z, masked) : masked);
#elif defined(CAREFUL)
    vec4 below = texelFetch(image, ivec2(gl_FragCoord.xy), 0);
    if (below.a > 0.5) {
        discard;
    }
    if (sampled.a > 0.5) {
        rgb = blended.x == 0.5 ? above + below.rgb * 0.5
            : blended.w > 0.5 ? below.rgb - above
            : above + below.rgb;
    }
    color = vec4(rgb, max(sampled.a * mask.x, mask.y));
#else
    color = vec4(rgb, max(sampled.a * mask.x, mask.y));
#endif
}

#endif
#endif

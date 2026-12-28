// Stencil-then-cover shaders. Vertex positions arrive already in NDC.
//
// One source for both backends: each entry point is compiled with dxc to DXIL (ps_6_0 and
// vs_6_0) and to SPIR-V (dxc -spirv). See shaders/build.sh.
//
// Binding numbers match the register numbers below. Every pipeline's bind group layout lists
// only the bindings its entry point uses.

// Byte layout (640 bytes): header, then the colour and geometry vectors, then 16 stops of
// offset and colour, then the pattern matrix and size, then the drawn image's source rectangle.
struct PaintData {
    uint kind;        // 0 solid, 1 linear, 2 radial, 3 pattern
    uint space;       // 0 sRGB interpolation, 1 linear (stop colours are pre-decoded)
    uint spread;      // 0 pad, 1 repeat, 2 reflect
    uint count;       // number of stops in use
    float4 color;     // solid colour (straight alpha)
    float4 geom;      // linear: start.xy, end.xy; radial: centre.xy, radius
    float4 inv;       // device-to-user matrix: a, b, c, d
    float4 inv_ef;    // device-to-user translation: e, f
    float4 offsets[16];
    float4 colors[16];
    float4 pat;       // pattern: image-from-user matrix a, b, c, d
    float4 pat_ef;    // pattern: e, f, image width, image height
    float4 crop;      // drawn image: source x, y, width, height (width 0 means no crop)
};

cbuffer PaintBuffer : register(b0) { PaintData paint; }
// Clip layer (or a 1x1 white texture when there is no clip). The value is in the red channel.
Texture2D<float4> clip_tex : register(t1);
// The pattern's image, as premultiplied floats (a 1x1 stand-in when no pattern is used).
Texture2D<float4> pat_tex : register(t2);
cbuffer BlendModeBuffer : register(b3) { uint4 blend_mode; }
// The canvas copy under a blended fill.
Texture2D<float4> dst_tex : register(t5);
// A group layer, or the mask of a blurred shadow.
Texture2D<float4> group_tex : register(t6);
cbuffer GroupAlphaBuffer : register(b7) { float4 group_alpha; }
cbuffer BlurBuffer : register(b8) { int4 blur_p; }

struct VsOut {
    float4 pos : SV_Position;
};

VsOut vs_main(float2 p : TEXCOORD0) {
    VsOut o;
    o.pos = float4(p, 0.0, 1.0);
    return o;
}

float4 fs_empty(float4 frag : SV_Position) : SV_Target0 {
    return float4(0.0, 0.0, 0.0, 0.0);
}

// The red channel of `tex` at the pixel `frag`, clamped to the texture.
float texel(Texture2D<float4> tex, float2 frag) {
    uint w, h;
    tex.GetDimensions(w, h);
    int2 p = clamp(int2(floor(frag)), int2(0, 0), int2(int(w) - 1, int(h) - 1));
    return tex.Load(int3(p, 0)).r;
}

// Clip layer computation: parent layer value wherever the path winds.
float4 fs_clip(float4 frag : SV_Position) : SV_Target0 {
    return float4(texel(clip_tex, frag.xy), 0.0, 0.0, 0.0);
}

float3 linear_to_srgb_vec(float3 c) {
    float3 hi = 1.055 * pow(c, float3(1.0 / 2.4, 1.0 / 2.4, 1.0 / 2.4)) - float3(0.055, 0.055, 0.055);
    float3 lo = c * 12.92;
    return float3(
        c.r <= 0.0031308 ? lo.r : hi.r,
        c.g <= 0.0031308 ? lo.g : hi.g,
        c.b <= 0.0031308 ? lo.b : hi.b);
}

float spread_t(float t) {
    if (paint.spread == 1u) {
        return t - floor(t);
    }
    if (paint.spread == 2u) {
        float m = t - 2.0 * floor(t * 0.5);
        return m > 1.0 ? 2.0 - m : m;
    }
    return clamp(t, 0.0, 1.0);
}

// Mirrors tpt_color_stub::interpolate, including its boundary rules.
float4 gradient(float t) {
    uint n = paint.count;
    if (n == 0u) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float4 c = paint.colors[n - 1u];
    if (t <= paint.offsets[0].x) {
        c = paint.colors[0];
    } else if (t >= paint.offsets[n - 1u].x) {
        c = paint.colors[n - 1u];
    } else {
        for (uint i = 0u; i + 1u < n; i = i + 1u) {
            float o0 = paint.offsets[i].x;
            float o1 = paint.offsets[i + 1u].x;
            if (t >= o0 && t <= o1) {
                float span = o1 - o0;
                if (span <= 0.0) {
                    c = paint.colors[i + 1u];
                } else {
                    c = lerp(paint.colors[i], paint.colors[i + 1u], (t - o0) / span);
                }
                break;
            }
        }
    }
    if (paint.space == 1u) {
        return float4(linear_to_srgb_vec(c.rgb), c.a);
    }
    return c;
}

// The pattern's colour at this pixel, straight alpha. The image repeats in its own pixels.
float4 pattern_sample(float2 frag) {
    float2 u = float2(
        paint.inv.x * frag.x + paint.inv.z * frag.y + paint.inv_ef.x,
        paint.inv.y * frag.x + paint.inv.w * frag.y + paint.inv_ef.y);
    float2 size = paint.pat_ef.zw;
    float2 q = float2(
        paint.pat.x * u.x + paint.pat.z * u.y + paint.pat_ef.x,
        paint.pat.y * u.x + paint.pat.w * u.y + paint.pat_ef.y);
    bool cropped = paint.crop.z > 0.0;
    if (cropped) {
        // A drawn image: nothing outside its source rectangle, and no repeat.
        if (q.x < paint.crop.x || q.x >= paint.crop.x + paint.crop.z
            || q.y < paint.crop.y || q.y >= paint.crop.y + paint.crop.w) {
            return float4(0.0, 0.0, 0.0, 0.0);
        }
    }
    // Pattern: the image repeats. Drawn image: the sample is the pixel the point falls in.
    float2 at = floor(q - floor(q / size) * size);
    if (cropped) {
        at = floor(q);
    }
    uint w, h;
    pat_tex.GetDimensions(w, h);
    int2 p = clamp(int2(at), int2(0, 0), int2(int(w) - 1, int(h) - 1));
    float4 px = pat_tex.Load(int3(p, 0));
    if (px.a <= 0.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    return float4(px.rgb / px.a, px.a);
}

// Straight colour of the paint at this pixel, with the clip's coverage in its alpha.
float4 paint_color(float2 frag) {
    float4 c = paint.color;
    if (paint.kind == 3u) {
        c = pattern_sample(frag);
    } else if (paint.kind != 0u) {
        float2 u = float2(
            paint.inv.x * frag.x + paint.inv.z * frag.y + paint.inv_ef.x,
            paint.inv.y * frag.x + paint.inv.w * frag.y + paint.inv_ef.y);
        float t = 0.0;
        if (paint.kind == 1u) {
            float2 s = paint.geom.xy;
            float2 d = paint.geom.zw - s;
            float len2 = dot(d, d);
            if (len2 > 0.0) {
                t = dot(u - s, d) / len2;
            }
        } else {
            if (paint.geom.z > 0.0) {
                t = distance(u, paint.geom.xy) / paint.geom.z;
            }
        }
        c = gradient(spread_t(t));
    }
    return float4(c.rgb, c.a * texel(clip_tex, frag));
}

float4 fs_fill(float4 frag : SV_Position) : SV_Target0 {
    float4 c = paint_color(frag.xy);
    return float4(c.rgb * c.a, c.a);
}

float luminosity(float3 c) {
    return dot(c, float3(0.3, 0.59, 0.11));
}

// Pulls an out-of-range colour back into [0, 1] while keeping its luminosity (ClipColor).
float3 clip_color(float3 c) {
    float l = luminosity(c);
    float n = min(min(c.r, c.g), c.b);
    float x = max(max(c.r, c.g), c.b);
    float3 o = c;
    if (n < 0.0 && l - n > 0.0) {
        o = float3(l, l, l) + (o - float3(l, l, l)) * l / (l - n);
    }
    if (x > 1.0 && x - l > 0.0) {
        o = float3(l, l, l) + (o - float3(l, l, l)) * (1.0 - l) / (x - l);
    }
    return o;
}

float3 set_lum(float3 c, float l) {
    return clip_color(c + float3(l, l, l) - luminosity(c));
}

float saturation(float3 c) {
    return max(max(c.r, c.g), c.b) - min(min(c.r, c.g), c.b);
}

// Rescales the colour to spread `s`, keeping the order of its channels (SetSat).
float3 set_sat(float3 c, float s) {
    float cmax = max(max(c.r, c.g), c.b);
    float cmin = min(min(c.r, c.g), c.b);
    if (cmax > cmin) {
        return (c - float3(cmin, cmin, cmin)) * s / (cmax - cmin);
    }
    return float3(0.0, 0.0, 0.0);
}

// The separable modes, one channel at a time. Modes 1 to 7 in `BlendMode` order.
float separable(uint mode, float b, float s) {
    if (mode == 1u) {
        return b * s;
    }
    if (mode == 2u) {
        return b + s - b * s;
    }
    if (mode == 3u) {
        // Overlay is hard light with the roles of backdrop and source swapped.
        if (b <= 0.5) {
            return s * 2.0 * b;
        }
        float t = 2.0 * b - 1.0;
        return s + t - s * t;
    }
    if (mode == 4u) {
        return min(b, s);
    }
    if (mode == 5u) {
        return max(b, s);
    }
    if (mode == 6u) {
        return abs(b - s);
    }
    return b + s - 2.0 * b * s;
}

// B(backdrop, source) of the W3C spec, on unpremultiplied colours.
float3 blend_rgb(uint mode, float3 cb, float3 cs) {
    if (mode == 8u) {
        return set_lum(set_sat(cs, saturation(cb)), luminosity(cb));
    }
    if (mode == 9u) {
        return set_lum(set_sat(cb, saturation(cs)), luminosity(cb));
    }
    if (mode == 10u) {
        return set_lum(cs, luminosity(cb));
    }
    if (mode == 11u) {
        return set_lum(cb, luminosity(cs));
    }
    return float3(
        separable(mode, cb.r, cs.r),
        separable(mode, cb.g, cs.g),
        separable(mode, cb.b, cs.b));
}

// Premultiplied source-over with a blend: Cr = (1 - ab) Cs + (1 - as) Cb + as ab B(cb, cs).
// Blends one straight-colour source pixel `c` over the canvas copy at `at`. Only used for
// non-normal modes, so the blend pipeline replaces the target outright.
float4 blend_over(float2 at, float4 c) {
    float as_ = c.a;
    int2 p = int2(floor(at));
    float4 d = dst_tex.Load(int3(p, 0));
    float ab = d.a;
    float3 cb = float3(0.0, 0.0, 0.0);
    if (ab > 0.0) {
        cb = d.rgb / ab;
    }
    float3 b = blend_rgb(blend_mode.x, cb, c.rgb);
    float3 out_rgb = (1.0 - ab) * (c.rgb * as_) + (1.0 - as_) * d.rgb + as_ * ab * b;
    return float4(out_rgb, as_ + ab * (1.0 - as_));
}

float4 fs_fill_blend(float4 frag : SV_Position) : SV_Target0 {
    return blend_over(frag.xy, paint_color(frag.xy));
}

// Groups: a finished layer is composited onto what is below, scaled by its alpha. The output is
// premultiplied, and the pipeline blends it source-over.
float4 fs_composite(float4 frag : SV_Position) : SV_Target0 {
    float4 p = group_tex.Load(int3(int2(floor(frag.xy)), 0));
    return p * group_alpha.x;
}

// Blurred shadows. A blur pass reads `group_tex` (the mask, or the scratch copy of it) and
// averages `2r + 1` pixels along `blur_p.yz`, with zero outside the canvas. `blur_p` is
// (r, dx, dy, unused).
float4 fs_blur(float4 frag : SV_Position) : SV_Target0 {
    int2 p = int2(floor(frag.xy));
    uint w, h;
    group_tex.GetDimensions(w, h);
    int2 dims = int2(int(w), int(h));
    int r = blur_p.x;
    int2 d = blur_p.yz;
    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    for (int k = -r; k <= r; k = k + 1) {
        int2 q = p + d * k;
        if (q.x >= 0 && q.y >= 0 && q.x < dims.x && q.y < dims.y) {
            sum = sum + group_tex.Load(int3(q, 0));
        }
    }
    return sum / float(2 * r + 1);
}

// The paint, with its alpha scaled by the blurred mask at this pixel (the mask's alpha).
float4 masked_paint(float2 at) {
    float4 c = paint_color(at);
    c.a = c.a * group_tex.Load(int3(int2(floor(at)), 0)).a;
    return c;
}

float4 fs_mask_fill(float4 frag : SV_Position) : SV_Target0 {
    float4 c = masked_paint(frag.xy);
    return float4(c.rgb * c.a, c.a);
}

float4 fs_mask_fill_blend(float4 frag : SV_Position) : SV_Target0 {
    return blend_over(frag.xy, masked_paint(frag.xy));
}

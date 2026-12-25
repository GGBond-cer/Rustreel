// Shared post-processing pixel shaders for the blurred stage background.
// Compiled twice:
//   fxc /T ps_5_0 /E blur_ps /Fo blur_ps.cso post.hlsl
//   fxc /T ps_5_0 /E blit_ps /Fo blit_ps.cso post.hlsl
//   fxc /T ps_5_0 /E bg_ps /Fo bg_ps.cso post.hlsl
//   overlay2_ps is compiled once at runtime via D3DCompiler_47.dll (no fxc required).

cbuffer PostParams : register(b0)
{
    float4 p0; // blur: xy = texel step direction; blit: x = brightness multiplier
};

Texture2D<float4> tex : register(t0);
Texture2D<float4> tex_dyn : register(t1);
SamplerState       samp : register(s0);

struct VSOut
{
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

// Two premultiplied-alpha UI layers (static on t0, dynamic on t1) over back buffer in one pass.
// Result Cs = d + s*(1-d.a), As = d.a + s.a*(1-d.a); with blend (ONE, INV_SRC_ALPHA):
// Cs + D*(1-As) = d + s*(1-d.a) + D*(1-d.a)*(1-s.a), identical to static->dynamic two draws.
float4 overlay2_ps(VSOut i) : SV_Target
{
    float4 s = tex.Sample(samp, i.uv);
    float4 d = tex_dyn.Sample(samp, i.uv);
    float inv_da = 1.0 - d.a;
    return float4(d.rgb + s.rgb * inv_da, d.a + s.a * inv_da);
}

float4 blur_ps(VSOut i) : SV_Target
{
    // 9-tap separable Gaussian (sigma ~2.1 texels, offsets stepped by 1.5 texels).
    static const float w0 = 0.2270270;
    static const float w1 = 0.1945946;
    static const float w2 = 0.1216216;
    static const float w3 = 0.0540541;
    static const float w4 = 0.0162162;
    float2 d = p0.xy * 1.5;
    float4 c = tex.Sample(samp, i.uv) * w0;
    c += (tex.Sample(samp, i.uv + d) + tex.Sample(samp, i.uv - d)) * w1;
    c += (tex.Sample(samp, i.uv + d * 2.0) + tex.Sample(samp, i.uv - d * 2.0)) * w2;
    c += (tex.Sample(samp, i.uv + d * 3.0) + tex.Sample(samp, i.uv - d * 3.0)) * w3;
    c += (tex.Sample(samp, i.uv + d * 4.0) + tex.Sample(samp, i.uv - d * 4.0)) * w4;
    return float4(c.rgb, 1.0);
}

float4 blit_ps(VSOut i) : SV_Target
{
    float4 c = tex.Sample(samp, i.uv);
    return float4(c.rgb * p0.x, 1.0);
}

// Stage backdrop aligned with the Douyin PC portrait-player reference (frame-by-frame measured):
// blurred non-uniformly stretched fill -> darken x0.77 -> four-edge vignette.
// Edge fade: each edge ramps from 0.62 at the border to 1.0 over ~15.7% of the stage height
// (curve 1 - 0.38*(1-t)^2.5); the four edges multiply (corners darker).
// p0.x = brightness; p0.y / p0.z = stage width / height (px); p0.w = vignette width (px, <=0 disables).
float4 bg_ps(VSOut i) : SV_Target
{
    float4 c = tex.Sample(samp, i.uv);
    float2 px = i.uv * float2(p0.y, p0.z);
    float dx = min(px.x, p0.y - px.x);
    float dy = min(px.y, p0.z - px.y);
    float tx = (p0.w > 0.0) ? saturate(dx / p0.w) : 1.0;
    float ty = (p0.w > 0.0) ? saturate(dy / p0.w) : 1.0;
    float vx = 1.0 - 0.38 * pow(1.0 - tx, 2.5);
    float vy = 1.0 - 0.38 * pow(1.0 - ty, 2.5);
    return float4(c.rgb * (p0.x * vx * vy), 1.0);
}

// v1.0.87 缩放清晰度：合成插帧前景 RGBA Catmull-Rom bicubic 16-tap，与 NV12 真实帧
// 缩放统一，消除静止画面真假帧清晰度呼吸（实测双线性合成帧 vs bicubic 真实帧 delta 37.9%）。
// p0.y/p0.z = 源 texel 步长 (1/fw, 1/fh)；p0.x = brightness。
float4 blit_bicubic_ps(VSOut i) : SV_Target
{
    float2 texel = float2(p0.y, p0.z);
    float2 lo = texel * 0.5;
    float2 hi = max(1.0 - texel * 0.5, lo);
    float2 coord = i.uv / texel - 0.5;
    float2 ic = floor(coord);
    float2 f = coord - ic;
    float2 f2 = f * f, f3 = f2 * f;
    float2 w0 = -0.5 * f3 + f2 - 0.5 * f;
    float2 w1 =  1.5 * f3 - 2.5 * f2 + 1.0;
    float2 w2 = -1.5 * f3 + 2.0 * f2 + 0.5 * f;
    float2 w3 =  0.5 * f3 - 0.5 * f2;
    float wx[4] = { w0.x, w1.x, w2.x, w3.x };
    float wy[4] = { w0.y, w1.y, w2.y, w3.y };
    float3 sum = float3(0.0, 0.0, 0.0);
    [unroll] for (int j = 0; j < 4; j++)
    {
        [unroll] for (int i2 = 0; i2 < 4; i2++)
        {
            float2 suv = (ic + float2(i2 - 1, j - 1) + 0.5) * texel;
            sum += tex.SampleLevel(samp, clamp(suv, lo, hi), 0).rgb * (wx[i2] * wy[j]);
        }
    }
    return float4(sum * p0.x, 1.0);
}

// P1-1: luma-only edge-adaptive sharpening for the interpolated RGBA frame path, matching the
// NV12 path's CAS-style look so real and synthesized frames stay visually consistent.
// p0.x = brightness multiplier, p0.y/p0.z = source texel steps (1/tex_w, 1/tex_h).
float4 cas_ps(VSOut i) : SV_Target
{
    static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);
    float2 texel = float2(p0.y, p0.z);
    float2 lo = texel * 0.5;
    float2 hi = max(1.0 - lo, lo);
    float2 uv = clamp(i.uv, lo, hi);

    float3 c  = tex.SampleLevel(samp, uv, 0).rgb;
    float3 l  = tex.SampleLevel(samp, clamp(uv - float2(texel.x, 0.0), lo, hi), 0).rgb;
    float3 r  = tex.SampleLevel(samp, clamp(uv + float2(texel.x, 0.0), lo, hi), 0).rgb;
    float3 u  = tex.SampleLevel(samp, clamp(uv - float2(0.0, texel.y), lo, hi), 0).rgb;
    float3 d  = tex.SampleLevel(samp, clamp(uv + float2(0.0, texel.y), lo, hi), 0).rgb;

    float lc = dot(c, LUMA);
    float ll = dot(l, LUMA);
    float lr = dot(r, LUMA);
    float lu = dot(u, LUMA);
    float ld = dot(d, LUMA);
    float avg = (ll + lr + lu + ld) * 0.25;
    float mn = min(lc, min(min(ll, lr), min(lu, ld)));
    float mx = max(lc, max(max(ll, lr), max(lu, ld)));
    float contrast = mx - mn;
    float limit = contrast * 0.5;
    float delta = clamp((lc - avg) * 0.65 * saturate(contrast * 6.0), -limit, limit);
    float out_l = saturate(lc + delta);
    delta = out_l - lc;
    return float4(saturate(c * p0.x + delta), 1.0);
}
// 9.0-compatible premultiplied-alpha UI overlay composite (samples full-window D2D layer texture).
float4 overlay_ps(VSOut i) : SV_Target
{
    return tex.Sample(samp, i.uv);
}

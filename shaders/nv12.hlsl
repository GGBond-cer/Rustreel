// NV12 (D3D11 texture-array slice, Y=R8_UNORM, UV=R8G8_UNORM) -> RGB full-screen draw
cbuffer Params : register(b0)
{
    float4 yparams;   // x: y_sub, y: y_mul, z: c_sub, w: c_mul
    float4 yuv2rgb;   // x: rv, y: gu, z: gv, w: bu
    float4 uvscale;   // x: fw/tex_w, y: fh/tex_h, z/w: unused
};

Texture2D<float>   texY  : register(t0);
Texture2D<float2>  texUV : register(t1);
SamplerState       samp  : register(s0);

struct VSOut
{
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint id : SV_VertexID)
{
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.uv  = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}

float4 yuv_to_rgb(float Y, float2 UV)
{
    float  y  = (Y - yparams.x) * yparams.y;
    float  u  = (UV.x - yparams.z) * yparams.w;
    float  v  = (UV.y - yparams.z) * yparams.w;
    float  r  = y + yuv2rgb.x * v;
    float  g  = y - yuv2rgb.y * u - yuv2rgb.z * v;
    float  b  = y + yuv2rgb.w * u;
    return float4(saturate(float3(r, g, b)), 1.0);
}

float4 ps_main(VSOut i) : SV_Target
{
    float2 uv = i.uv * uvscale.xy;
    float  Y  = texY.Sample(samp, uv);
    float2 UV = texUV.Sample(samp, uv);
    return yuv_to_rgb(Y, UV);
}

// P1-1: luma-only edge-adaptive sharpening (FSR1/CAS-style 5-tap), converted to RGB with the
// untouched chroma plane so upscaled text/edges crisp up without colour fringing.
// uvscale.zw carries one source texel step (1/tex_w, 1/tex_h); chroma is sampled once as usual.
float4 ps_cas(VSOut i) : SV_Target
{
    float2 uvmax = uvscale.xy;
    float2 texel = uvscale.zw;
    float2 uv = i.uv * uvmax;
    float2 lo = texel * 0.5;
    float2 hi = max(uvmax - texel * 0.5, lo);
    float2 c = clamp(uv, lo, hi);

    float Yc = texY.SampleLevel(samp, c, 0);
    float Yl = texY.SampleLevel(samp, clamp(c - float2(texel.x, 0.0), lo, hi), 0);
    float Yr = texY.SampleLevel(samp, clamp(c + float2(texel.x, 0.0), lo, hi), 0);
    float Yu = texY.SampleLevel(samp, clamp(c - float2(0.0, texel.y), lo, hi), 0);
    float Yd = texY.SampleLevel(samp, clamp(c + float2(0.0, texel.y), lo, hi), 0);

    float avg = (Yl + Yr + Yu + Yd) * 0.25;
    float mn = min(Yc, min(min(Yl, Yr), min(Yu, Yd)));
    float mx = max(Yc, max(max(Yl, Yr), max(Yu, Yd)));
    float contrast = mx - mn;
    // Edge-adaptive: sharpen only where there is local contrast, and clamp the correction to half
    // the local range so ringing / compression noise is not amplified.
    float limit = contrast * 0.5;
    float delta = clamp((Yc - avg) * 0.65 * saturate(contrast * 6.0), -limit, limit);
    float Y = saturate(Yc + delta);

    float2 UV = texUV.Sample(samp, uv);
    return yuv_to_rgb(Y, UV);
}

// v1.0.87 缩放清晰度：Catmull-Rom bicubic 直接 16-tap luma 采样。
// 双线性放大糊、缩小丢细节；Catmull-Rom 更锐利且放大缩小通用。chroma 仍双线性
// （人眼对色度分辨率不敏感）。uvscale.zw = 源 texel 步长 (1/tex_w, 1/tex_h)。
// 注意：Catmull-Rom 含负权重，不能用 4-tap 硬件双线性 trick（会退化回双线性），
// 故在 texel 中心显式 16 次 SampleLevel 加权。
float sample_y_bicubic(float2 uv, float2 texel, float2 uvmax)
{
    float2 lo = texel * 0.5;
    float2 hi = max(uvmax - texel * 0.5, lo);
    float2 coord = uv / texel - 0.5;
    float2 ic = floor(coord);
    float2 f = coord - ic;
    float2 f2 = f * f, f3 = f2 * f;
    float2 w0 = -0.5 * f3 + f2 - 0.5 * f;
    float2 w1 =  1.5 * f3 - 2.5 * f2 + 1.0;
    float2 w2 = -1.5 * f3 + 2.0 * f2 + 0.5 * f;
    float2 w3 =  0.5 * f3 - 0.5 * f2;
    float wx[4] = { w0.x, w1.x, w2.x, w3.x };
    float wy[4] = { w0.y, w1.y, w2.y, w3.y };
    float sum = 0.0;
    [unroll] for (int j = 0; j < 4; j++)
    {
        [unroll] for (int i = 0; i < 4; i++)
        {
            float2 suv = (ic + float2(i - 1, j - 1) + 0.5) * texel;
            sum += texY.SampleLevel(samp, clamp(suv, lo, hi), 0) * wx[i] * wy[j];
        }
    }
    return sum;
}

float4 ps_bicubic(VSOut i) : SV_Target
{
    float2 uvmax = uvscale.xy;
    float2 texel = uvscale.zw;
    float2 uv = i.uv * uvmax;
    float  Y  = sample_y_bicubic(uv, texel, uvmax);
    float2 UV = texUV.Sample(samp, uv);
    return yuv_to_rgb(Y, UV);
}
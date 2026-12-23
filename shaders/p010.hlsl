// P010 (D3D11 texture-array slice, Y=R16_UNORM, UV=R16G16_UNORM) -> RGB full-screen draw.
// 10-bit limited/full range + per-frame HDR metadata path:
//   hdr.x: 0 = SDR direct, 1 = PQ (ST.2084), 2 = HLG (ARIB STD-B67)
//   hdr.y: 1 = wide gamut BT.2020 -> BT.709 conversion enabled
//   hdr.z: 1 = full range (JPEG), 0 = limited (MPEG, default)
// Same tone/gamut mapping as src/probe_p010.rs reference conversion (stage 0验收用).
cbuffer Params : register(b0)
{
    float4 yparams;   // x: y_sub, y: y_mul, z: c_sub, w: c_mul (unused for P010; 10-bit uses yparams below)
    float4 yuv2rgb;   // x: rv, y: gu, z: gv, w: bu
    float4 uvscale;   // x: fw/tex_w, y: fh/tex_h, z/w: 1/tex_w, 1/tex_h
    float4 hdr;       // x: mode(0 SDR/1 PQ/2 HLG), y: wide, z: full_range, w: unused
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

// R16_UNORM sample -> normalized 10-bit code value [0,1023].
float to10(float s)
{
    return s * (65535.0 / 64.0);
}

float3 pq_eotf(float3 e)
{
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    e = clamp(e, 0.0, 1.0);
    float3 p = pow(e, 1.0 / m2);
    float3 num = max(p - c1, 0.0);
    float3 den = max(c2 - c3 * p, 1e-6);
    return pow(num / den, 1.0 / m1);
}

float3 hlg_eotf(float3 e)
{
    const float a = 0.17883277;
    const float b = 0.28466892;
    const float c = 0.55991073;
    e = clamp(e, 0.0, 1.0);
    float3 lo = e * e / 3.0;
    float3 hi = (exp((e - c) / a) + b) / 12.0;
    return lerp(hi, lo, step(e, 0.5));
}

float bt709_oetf(float l)
{
    l = clamp(l, 0.0, 1.0);
    float lo = 4.5 * l;
    float hi = 1.099 * pow(l, 0.45) - 0.099;
    return lerp(hi, lo, step(l, 0.018));
}

float bt709_inv_oetf(float v)
{
    v = clamp(v, 0.0, 1.0);
    float lo = v / 4.5;
    float hi = pow((v + 0.099) / 1.099, 1.0 / 0.45);
    return lerp(hi, lo, step(v, 0.081));
}

float tone_map(float x)
{
    x = max(x, 0.0);
    return x <= 0.6 ? x : 0.6 + 0.4 * (1.0 - exp(-(x - 0.6) / 0.4));
}

float3 m2020_to_709(float3 c)
{
    // rows: BT.2020 -> BT.709 linear gamut (same coefficients as probe_p010.rs)
    float r = 1.6604910 * c.r - 0.5876411 * c.g - 0.0728499 * c.b;
    float g = -0.1245505 * c.r + 1.1328999 * c.g - 0.0083494 * c.b;
    float b = -0.0181508 * c.r - 0.1005789 * c.g + 1.1187297 * c.b;
    return float3(r, g, b);
}

float3 convert_10(float y16, float2 uv16)
{
    bool full = hdr.z > 0.5;
    float ysub  = full ? 0.0 : 64.0;
    float yspan = full ? 1023.0 : 876.0;
    float cmid  = 512.0;
    float cspan = full ? 1023.0 : 896.0;
    float yn = (to10(y16) - ysub) / yspan;
    float un = (to10(uv16.x) - cmid) / cspan;
    float vn = (to10(uv16.y) - cmid) / cspan;
    float r = yn + yuv2rgb.x * vn;
    float g = yn - yuv2rgb.y * un - yuv2rgb.z * vn;
    float b = yn + yuv2rgb.w * un;
    float3 rgb = float3(r, g, b);
    int mode = (int)(hdr.x + 0.5);
    bool wide = hdr.y > 0.5;
    float3 outrgb = rgb;
    if (mode == 1 || mode == 2)
    {
        float3 lin = mode == 1 ? pq_eotf(rgb) * (10000.0 / 203.0) : hlg_eotf(rgb) * (1000.0 / 203.0);
        if (wide)
        {
            lin = max(m2020_to_709(lin), 0.0);
        }
        outrgb = float3(bt709_oetf(tone_map(lin.r)), bt709_oetf(tone_map(lin.g)), bt709_oetf(tone_map(lin.b)));
    }
    else if (wide)
    {
        float3 lin = float3(bt709_inv_oetf(r), bt709_inv_oetf(g), bt709_inv_oetf(b));
        lin = max(m2020_to_709(lin), 0.0);
        outrgb = float3(bt709_oetf(lin.r), bt709_oetf(lin.g), bt709_oetf(lin.b));
    }
    return outrgb;
}

float4 ps_main(VSOut i) : SV_Target
{
    float2 uv = i.uv * uvscale.xy;
    float  Y  = texY.Sample(samp, uv);
    float2 UV = texUV.Sample(samp, uv);
    return float4(saturate(convert_10(Y, UV)), 1.0);
}

// P1-1 CAS-style 5-tap luma-only sharpen for 10-bit luma (normalized 0..1 after range scaling).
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
    float limit = contrast * 0.5;
    float delta = clamp((Yc - avg) * 0.65 * saturate(contrast * 6.0), -limit, limit);
    float Y = Yc + delta;

    float2 UV = texUV.Sample(samp, uv);
    return float4(saturate(convert_10(Y, UV)), 1.0);
}
// FSR1 EASU (Edge Adaptive Spatial Upsampling) luma upscaler for NV12 decoded video frames.
//
// Uses the AMD FidelityFX Super Resolution 1 (FSR 1) v1.20210629 header:
//   shaders/third_party/ffx_fsr1.h  (MIT; see shaders/third_party/README.md)
// The single-pass EASU kernel replaces the Catmull-Rom bicubic luma upscaler only when the
// display stage is larger than the source frame; downscale keeps the bicubic path.
// Only the luma (Y) plane goes through EASU (R=G=B=Y so the shared FsrEasuF kernel drives its
// directional analysis from Y); chroma stays bilinear, exactly like the bicubic path, and the
// untouched YUV->RGB matrix produces the final pixel.
#define A_GPU 1
#define A_HLSL 1
#define FSR_EASU_F 1
#include "third_party/ffx_a_fsr.h"

cbuffer FsrCB : register(b0)
{
    float4 a0;   // yparams: x y_sub, y y_mul, z c_sub, w c_mul
    float4 a1;   // yuv2rgb: x rv, y gu, z gv, w bu
    float4 a2;   // uvscale: xy = fw/tex_w, fh/tex_h
    uint4  con0; // FsrEasuCon constants (input viewport / input size / output size)
    uint4  con1;
    uint4  con2;
    uint4  con3;
    float4 rect; // zw = output viewport size in pixels (w, h)
};

Texture2D<float>  texY  : register(t0);
Texture2D<float2> texUV : register(t1);
SamplerState      samp  : register(s0);

AF4 FsrEasuRF(AF2 p) { return texY.Gather(samp, p, int2(0, 0)); }
AF4 FsrEasuGF(AF2 p) { return FsrEasuRF(p); }
AF4 FsrEasuBF(AF2 p) { return FsrEasuRF(p); }

#include "third_party/ffx_fsr1.h"

struct VSOut
{
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

float4 yuv_to_rgb(float Y, float2 UV)
{
    float y = (Y - a0.x) * a0.y;
    float u = (UV.x - a0.z) * a0.w;
    float v = (UV.y - a0.z) * a0.w;
    float r = y + a1.x * v;
    float g = y - a1.y * u - a1.z * v;
    float b = y + a1.w * u;
    return float4(saturate(float3(r, g, b)), 1.0);
}

float4 ps_easu_nv12(VSOut i) : SV_Target
{
    float2 outSize = max(rect.zw, float2(1.0, 1.0));
    uint2 mx = uint2(max(ceil(outSize) - 1.0, 0.0));
    AU2 ip = AU2(min(uint2(floor(i.uv * outSize)), mx));
    AF3 pix;
    FsrEasuF(pix, ip, con0, con1, con2, con3);
    float Y = pix.r;
    float2 uv = i.uv * a2.xy;
    float2 UV = texUV.SampleLevel(samp, uv, 0);
    return yuv_to_rgb(Y, UV);
}
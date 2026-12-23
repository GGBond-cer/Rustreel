// FSR1 EASU (Edge Adaptive Spatial Upsampling) RGB upscaler for interpolated RGBA frames.
//
// Uses the AMD FidelityFX Super Resolution 1 (FSR 1) v1.20210629 header:
//   shaders/third_party/ffx_fsr1.h  (MIT; see shaders/third_party/README.md)
// The synthesized (interpolated) frame is displayed at the same source geometry as the real
// NV12 frame, so it must use the same upscaler when the stage is larger than the source,
// otherwise the real/synthesized sharpness alternates ("static breathing", fixed in v1.0.87
// for the bicubic path). EASU itself never enters the optical-flow/synthesis path.
#define A_GPU 1
#define A_HLSL 1
#define FSR_EASU_F 1
#include "third_party/ffx_a_fsr.h"

cbuffer FsrCB : register(b0)
{
    float4 a0;   // x = brightness multiplier (1.0)
    float4 a1;   // unused
    float4 a2;   // unused
    uint4  con0; // FsrEasuCon constants (input viewport / input size / output size)
    uint4  con1;
    uint4  con2;
    uint4  con3;
    float4 rect; // zw = output viewport size in pixels (w, h)
};

Texture2D<float4> tex  : register(t0);
SamplerState      samp : register(s0);

AF4 FsrEasuRF(AF2 p) { return tex.GatherRed(samp, p, int2(0, 0)); }
AF4 FsrEasuGF(AF2 p) { return tex.GatherGreen(samp, p, int2(0, 0)); }
AF4 FsrEasuBF(AF2 p) { return tex.GatherBlue(samp, p, int2(0, 0)); }

#include "third_party/ffx_fsr1.h"

struct VSOut
{
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

float4 ps_easu_rgba(VSOut i) : SV_Target
{
    float2 outSize = max(rect.zw, float2(1.0, 1.0));
    uint2 mx = uint2(max(ceil(outSize) - 1.0, 0.0));
    AU2 ip = AU2(min(uint2(floor(i.uv * outSize)), mx));
    AF3 pix;
    FsrEasuF(pix, ip, con0, con1, con2, con3);
    return float4(pix * a0.x, 1.0);
}
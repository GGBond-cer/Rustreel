// AMD FidelityFX Contrast Adaptive Sharpening (CAS) final output pass.
//
// Uses the standalone legacy AMD FidelityFX-CAS HLSL headers:
//   shaders/third_party/ffx_cas.h
//   shaders/third_party/ffx_a.h
// from https://github.com/GPUOpen-Effects/FidelityFX-CAS (MIT license).
// Only the standalone CAS headers are vendored; no FidelityFX SDK is used.
//
// The pass runs on the already scaled video foreground region in the swap-chain
// back buffer (same resolution as the scratch copy), so it is a 3x3 no-scaling
// CAS sharpen for both down-scaled and up-scaled display conditions.
#define A_GPU 1
#define A_HLSL 1
#include "third_party/ffx_a.h"

cbuffer CasCB : register(b0)
{
    // x = CAS sharpness 0..1, y = full texture width, z = full texture height, w = unused
    float4 CasParam;
    // (min_x, min_y, max_x, max_y) foreground region in output pixels, max exclusive
    float4 CasRect;
    float4 CasPad0;
    float4 CasPad1;
};

Texture2D<float4> CasSrc : register(t0);

AF3 CasLoad(ASU2 p)
{
    int2 mn = int2(CasRect.x, CasRect.y);
    int2 mx = int2(CasRect.z, CasRect.w) - 1;
    int2 q = min(max(p, mn), mx);
    return CasSrc.Load(int3(q, 0)).rgb;
}

// Back buffer is UNORM sRGB-encoded; AMD's standalone CAS recommends the gamma 2.0
// approximation in CasInput()/output when an sRGB view is not available.
void CasInput(inout AF1 r, inout AF1 g, inout AF1 b)
{
    r *= r;
    g *= g;
    b *= b;
}

#include "third_party/ffx_cas.h"

float4 main(float4 pos : SV_Position) : SV_Target
{
    ASU2 ip = ASU2(int2(floor(pos.xy)));
    AF1 r = 0.0;
    AF1 g = 0.0;
    AF1 b = 0.0;

    AF1 sharpness = clamp(CasParam.x, 0.0, 1.0);
    // Same peak mapping as CasSetup() in ffx_cas.h: -1/(8 - 3*sharpness).
    AF1 peak = -1.0 / (8.0 - 3.0 * sharpness);
    AU4 const0 = AU4(0, 0, 0, 0);
    AU4 const1 = AU4(asuint(peak), 0, 0, 0);

    CasFilter(r, g, b, AU2(ip), const0, const1, true);

    r = sqrt(max(r, 0.0));
    g = sqrt(max(g, 0.0));
    b = sqrt(max(b, 0.0));
    return float4(r, g, b, 1.0);
}
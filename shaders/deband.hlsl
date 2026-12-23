// v1.0.79 deband (flash3kyuu/f3kdb-style gradient banding removal).
// Self-contained HLSL ps_5_0. Runs on the scaled video foreground region in the
// swap-chain back buffer BEFORE CAS, reading a scratch copy (same layout as CAS).
// Detects low-range smooth gradients (dark scenes / sky) and blends toward the
// local average plus a tiny stable dither to break 8-bit quantization banding.
// Conservative by default; high-detail pixels (range >= threshold) pass through.
cbuffer DebandCB : register(b0)
{
    // x = blend strength 0..1, y = full width, z = full height, w = unused
    float4 Param0;
    // (min_x, min_y, max_x, max_y) foreground region, max exclusive
    float4 Rect;
    // x = luma range threshold, y = grain amplitude, z = sample radius, w = unused
    float4 Param1;
    float4 Pad1;
};

Texture2D<float4> Src : register(t0);

float luma(float3 c) { return dot(c, float3(0.2126, 0.7152, 0.0722)); }

// stable per-pixel hash (no temporal term -> no flicker)
float hash21(int2 p)
{
    uint h = uint(p.x) * 374761393u + uint(p.y) * 668265263u;
    h = (h ^ (h >> 13)) * 1274126177u;
    h = h ^ (h >> 16);
    return float(h & 0xFFFFu) / 65535.0;
}

float3 loadc(int2 p, int2 mn, int2 mx)
{
    int2 q = min(max(p, mn), mx);
    float3 c = Src.Load(int3(q, 0)).rgb;
    return c * c; // approx linear (gamma 2.0), matches CAS convention
}

float4 main(float4 pos : SV_Position) : SV_Target
{
    int2 ip = int2(floor(pos.xy));
    int2 mn = int2(Rect.x, Rect.y);
    int2 mx = int2(Rect.z, Rect.w) - 1;

    float strength = clamp(Param0.x, 0.0, 1.0);
    float thr = max(Param1.x, 1e-4);
    float grain = Param1.y;
    int rad = int(clamp(Param1.z, 1.0, 3.0));

    float3 c = loadc(ip, mn, mx);
    float lc = luma(c);

    // 8-tap ring at radius rad
    float3 acc = c;
    float mnL = lc, mxL = lc;
    [unroll]
    for (int i = 0; i < 8; i++)
    {
        int2 off;
        if (i == 0) off = int2(rad, 0);
        else if (i == 1) off = int2(-rad, 0);
        else if (i == 2) off = int2(0, rad);
        else if (i == 3) off = int2(0, -rad);
        else if (i == 4) off = int2(rad, rad);
        else if (i == 5) off = int2(-rad, rad);
        else if (i == 6) off = int2(rad, -rad);
        else off = int2(-rad, -rad);
        float3 s = loadc(ip + off, mn, mx);
        float l = luma(s);
        mnL = min(mnL, l);
        mxL = max(mxL, l);
        acc += s;
    }
    float3 avg = acc / 9.0;
    float range = mxL - mnL;

    float3 outc = c;
    if (range < thr)
    {
        // smooth gradient: blend toward average, stronger as range shrinks
        float w = strength * (1.0 - range / thr);
        outc = lerp(c, avg, w);
        // stable dither to break quantization steps (only in smooth areas)
        float d = (hash21(ip) - 0.5) * grain;
        outc += d;
    }
    outc = sqrt(max(outc, 0.0));
    return float4(outc, 1.0);
}
// rust-dy 内置实时插帧：D3D11 Compute 管线（v2，对齐 LSFG 的实际做法）
//
// 编译：bash scripts/build_interp_shaders.sh
//
// ============================ 性能设计（对齐 LSFG）============================
// v1 的暴力块匹配：16x16 块 ±8 搜索 + 8x8 块 ±2 细化
//   = 289 候选 × 64 taps + 25 候选 × 64 taps ≈ 20096 次采样/线程
// LSFG2_X2_F_M_1 实测（fxc 反汇编）：24 taps，8 层堆叠约 192 taps
//   → 相差约 100 倍。这就是"性能提升 100 倍"的准确来源。
//
// LSFG 不做全搜索，它做**时间预测 + 小范围修正**：
//   1. 上一对帧的光流场作为预测 —— 视频相邻帧运动高度连续
//   2. 只在预测点附近做小范围修正（默认 ±2 = 25 候选 × 5 taps = 125 采样）
//   3. 3x3 中值平滑抑制离群
// 总采样量从 20096 降到 ~143/像素，约 140 倍，且多数落在预测点（cache 友好）。
//
// ============================ 多刷新率适配 ============================
// 时隙由 CPU 侧按 out_hz = src_fps * n 计算，本文件与刷新率无关。
// 光流搜索半径随质量档变化，不随刷新率变化（源帧率不变 → 帧间位移不变）。
//
// ============================ v1.0.66 性能/重影增量 ============================
// 1) cs_occl_blur 新 pass：遮挡 mask 的 5-tap 十字加权从 cs_blend（全分辨率、
//    每合成帧）前移到光流分辨率每对帧一次，blend 只采 1 次 mask（省 4 次全分辨率采样）。
// 2) cs_blend 低置信度运动区回退改为「更近真实帧」：线性 A/B 混合正是双影
//    （ghost 指标：S 与 A/B 都差 >32）的来源；静止区仍强制线性保护，
//    遮挡开关关闭分支保持 v1.0.60 逐位行为。
// 3) cs_jitter_flow 组内归约：逐像素采样口径不变（指标逐位可比），8x8 组内
//    groupshared 求和后每组仅 3 次原子加，原子操作量降 64 倍。
// 注：refine「预测命中早退」与「统计抽样改网格」均试验后回退：前者劣化锐利
//    边缘光流（fb_bad/ghost p95 上升），后者与周期纹理干涉造成指标混叠。

cbuffer IP : register(b0)
{
    float4 p0; // x: t(0..1)  y: 光流像素->全分辨率像素  z: 最大可信位移  w: 置信度 sigma
    float4 p1; // xy: 全分辨率倒数  zw: 光流分辨率倒数
    float4 p2; // x: 修正半径  y: 首帧标志(1=无预测)  z: 搜索上限(切镜饱和判定)  w: 保留
    float4 p3; // x: y_sub y: y_mul z: c_sub w: c_mul
    float4 p4; // x: rv y: gu z: gv w: bu
};

Texture2D<float>   texY   : register(t0);
Texture2D<float2>  texUV  : register(t1);
Texture2D<float>   texLA  : register(t0);
Texture2D<float>   texLB  : register(t1);
Texture2D<float2>  texPrev: register(t2);   // 上一对帧的光流（时间预测）
Texture2D<float2>  texCand: register(t2);   // 预测场
Texture2D<float2>  texFP  : register(t2);
Texture2D<float2>  texBP  : register(t3);
Texture2D<float2>  texCutBP : register(t3); // cs_cut 的后向光流（往返一致性）
Texture2D<float4>  texA   : register(t0);
Texture2D<float4>  texB   : register(t1);
SamplerState       samp   : register(s0);

RWTexture2D<float4> outRGBA : register(u0);
RWTexture2D<float>  outLuma : register(u0);
RWTexture2D<float2> outMV   : register(u0);
RWTexture2D<float>  outStat : register(u0);
Texture2D<float2>  texOccl : register(t4);
RWTexture2D<float2> outOccl : register(u0);

// ---------------------------------------------------------------- NV12 -> RGBA8（全分辨率）
// 与 nv12.hlsl 同一组色彩参数，保证生成帧与真实帧颜色一致（无色调漂移）。
// 注意解码器 D3D11VA 纹理是带对齐填充的（HEVC/AV1 宽高按 128 对齐，如
// 1920x1080 实际纹理 1920x1152），可见画面只占左上 fw x fh 区域。
// 真实帧上屏用 uv * (fw/tex_w, fh/tex_h) 映射；这里必须用同一 uv 比例
// (p0.z=1/tex_w, p0.w=1/tex_h)，否则合成帧会把底部 padding 也压进画面，
// 相对真实帧整体纵向拉伸 → 实测播放时真实/合成帧交替上下跳动。
[numthreads(8, 8, 1)]
void cs_nv12_to_rgb(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outRGBA.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    float2 uv = (float2(id.xy) + 0.5) * p0.zw;
    float  Y  = texY.SampleLevel(samp, uv, 0);
    float2 UV = texUV.SampleLevel(samp, uv, 0);
    float  y  = (Y - p3.x) * p3.y;
    float  u  = (UV.x - p3.z) * p3.w;
    float  v  = (UV.y - p3.z) * p3.w;
    float  r  = y + p4.x * v;
    float  g  = y - p4.y * u - p4.z * v;
    float  b  = y + p4.w * u;
    outRGBA[id.xy] = float4(saturate(float3(r, g, b)), 1.0);
}

// ---------------------------------------------------------------- Y -> 光流分辨率亮度（面积加权盒式降采样）
// stepf = 全分辨率像素 / 光流像素 = invFlow/invFull。
// 旧版用 nx=round(stepf) 的 2x2 采样：flow_scale=0.625 时 stepf=1.6 非整数，
// 每行/列采样中心相对真实像素中心偏移在 -0.4..+0.4 全分辨率像素之间周期变化，
// 光流网格的精细边缘相位错位 → 亚像素运动估计逐帧摆、合成帧相对真实帧上下抖动。
// 现按每个光流像素覆盖的连续区间 [id*stepf,(id+1)*stepf) 做精确面积加权平均，
// 采样中心严格落在 (id+0.5)*stepf，消除非整数缩放下的相位/混叠误差。
[numthreads(8, 8, 1)]
void cs_y_down(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outLuma.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    float2 stepf = p1.zw / p1.xy;
    float2 c0 = float2(id.xy) * stepf;
    float2 c1 = c0 + stepf;
    int ix0 = (int)floor(c0.x);
    int iy0 = (int)floor(c0.y);
    uint fw, fh;
    texY.GetDimensions(fw, fh);
    float acc = 0.0;
    float wsum = 0.0;
    [loop] for (int j = 0; j < 4; ++j)
    {
        int py = iy0 + j;
        float wy = min((float)py + 1.0, c1.y) - max((float)py, c0.y);
        if (wy <= 1e-6) continue;
        int cy = clamp(py, 0, (int)fh - 1);
        [loop] for (int i = 0; i < 4; ++i)
        {
            int px = ix0 + i;
            float wx = min((float)px + 1.0, c1.x) - max((float)px, c0.x);
            if (wx <= 1e-6) continue;
            int cx = clamp(px, 0, (int)fw - 1);
            float wgt = wx * wy;
            acc += texY.Load(int3(cx, cy, 0)) * wgt;
            wsum += wgt;
        }
    }
    outLuma[id.xy] = wsum > 1e-6 ? acc / wsum : 0.0;
}

// ---------------------------------------------------------------- 3x3 分量中值
void sort9(inout float v[9])
{
    [unroll] for (int i = 0; i < 9; ++i)
        [unroll] for (int j = i + 1; j < 9; ++j)
            if (v[j] < v[i]) { float t = v[i]; v[i] = v[j]; v[j] = t; }
}

// ---------------------------------------------------------------- 时间预测场
// 上一对帧的光流直接作为本对帧的预测（视频运动高度连续）。
// 同时 3x3 中值平滑，抑制单点错误向下一帧传播。
[numthreads(8, 8, 1)]
void cs_flow_predict(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outMV.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;

    // 首帧无预测：输出零场，修正阶段从 0 开始小范围搜索
    if (p2.y > 0.5)
    {
        outMV[id.xy] = float2(0, 0);
        return;
    }
    uint pw, ph;
    texPrev.GetDimensions(pw, ph);
    int2 c = clamp(int2(id.xy), int2(0, 0), int2((int)pw - 1, (int)ph - 1));
    float xs[9];
    float ys[9];
    int k = 0;
    [unroll] for (int j = -1; j <= 1; ++j)
        [unroll] for (int i = -1; i <= 1; ++i)
        {
            int2 q = clamp(c + int2(i, j), int2(0, 0), int2((int)pw - 1, (int)ph - 1));
            float2 m = texPrev.Load(int3(q, 0));
            xs[k] = m.x; ys[k] = m.y; k++;
        }
    sort9(xs);
    sort9(ys);
    outMV[id.xy] = float2(xs[4], ys[4]);
}

// 5-tap 十字 SAD（跨距 ±2 光流像素 ≈ ±3.2 全分辨率像素）：
// A 的 5 个采样点与 B 在 pa+cand 处对应点比较。
// 旧版 ±1 跨距只有 ±1.6px，运动边界附近的像素窗口常整个落在平坦色块内，
// 多个候选 SAD 并列 0，零流先验会选到错误的小位移 → 边缘撕裂/重影。
float flow_sad5(int2 pa, int2 cand, int2 lim, float a0, float aR, float aL, float aD, float aU)
{
    int2 pb = clamp(pa + cand, int2(0, 0), lim);
    float s = abs(a0 - texLB.Load(int3(pb, 0)));
    s += abs(aR - texLB.Load(int3(clamp(pb + int2(2, 0), int2(0, 0), lim), 0)));
    s += abs(aL - texLB.Load(int3(clamp(pb + int2(-2, 0), int2(0, 0), lim), 0)));
    s += abs(aD - texLB.Load(int3(clamp(pb + int2(0, 2), int2(0, 0), lim), 0)));
    s += abs(aU - texLB.Load(int3(clamp(pb + int2(0, -2), int2(0, 0), lim), 0)));
    return s;
}

// 粗搜索用 3-tap SAD（中心 + 右 + 下）：候选数是 9×9=81，只看 3 个点控制采样量。
// 粗搜索步长 2 光流像素，覆盖 ±8 流像素；再由精搜索 ±R 补到 ±10（均衡档 ±16 全分辨率像素），
// 足以跟上 1080p 30fps 动作/摇镜头的帧间位移（旧版 ±2 预测搜索只能到 ±3.2px）。
float flow_sad3(int2 pa, int2 cand, int2 lim, float a0, float aR, float aD)
{
    int2 pb = clamp(pa + cand, int2(0, 0), lim);
    float s = abs(a0 - texLB.Load(int3(pb, 0)));
    s += abs(aR - texLB.Load(int3(clamp(pb + int2(2, 0), int2(0, 0), lim), 0)));
    s += abs(aD - texLB.Load(int3(clamp(pb + int2(0, 2), int2(0, 0), lim), 0)));
    return s;
}

// 零流正则项：在低纹理/噪声/压缩平坦区，SAD 对多个候选几乎并列，必须给零流
// 一点先验，否则预测场会每帧随机走 1~2 像素并累积成 10px+ 的幽灵流（画面整片抖动）。
float flow_zero_prior(int2 cand)
{
    return 0.0001 * length(float2(cand));
}

// 预测（浮点，保留亚像素）+ 零流锚点粗搜索 + 小范围精搜索 + 抛物线亚像素修正
// 2026-12-19 真实视频修复：
//   旧版只在上一对帧的光流 predI 周围 ±2 搜索，且低纹理处直接复制 predF。
//   一旦预测场有偏差（换镜头/快速运动/噪声），±2 永远追不上真实位移，误差
//   逐帧累积成 10px+ 幽灵流：整张画面被错误 warp，肉眼就是上下抖/重影/闪烁。
//   现改为每对帧独立在零流附近做 9×9 粗搜索（步长 2）+ 锚点周围 ±R 精搜索，
//   预测场只作为其中一个候选参与比较，不再拥有“不可逃离”的搜索中心地位；
//   静止/低变化像素直接输出零流，避免锁死错误预测。
// ---------------------------------------------------------------- 粗网格块匹配（v1.1.3 金字塔粗层）
[numthreads(8, 8, 1)]
void cs_flow_coarse(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outMV.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    int2 lim = int2((int)w - 1, (int)h - 1);
    int2 pa = int2(id.xy);
    float2 scale_fc = p1.zw / max(p1.xy, float2(1.0, 1.0));
    int R = (int)round(p2.x);
    if (R < 1) R = 6;

    float a0 = texLA.Load(int3(pa, 0));
    float aR = texLA.Load(int3(clamp(pa + int2(1, 0), int2(0, 0), lim), 0));
    float aL = texLA.Load(int3(clamp(pa - int2(1, 0), int2(0, 0), lim), 0));
    float aD = texLA.Load(int3(clamp(pa + int2(0, 1), int2(0, 0), lim), 0));
    float aU = texLA.Load(int3(clamp(pa - int2(0, 1), int2(0, 0), lim), 0));

    float bestCost = 1e30;
    int2 bestG = int2(0, 0);
    [loop] for (int gy = -R; gy <= R; ++gy)
    {
        [loop] for (int gx = -R; gx <= R; ++gx)
        {
            int2 q = pa + int2(gx, gy);
            float sad = abs(a0 - texLB.Load(int3(clamp(q, int2(0, 0), lim), 0)))
                      + abs(aR - texLB.Load(int3(clamp(q + int2(1, 0), int2(0, 0), lim), 0)))
                      + abs(aL - texLB.Load(int3(clamp(q - int2(1, 0), int2(0, 0), lim), 0)))
                      + abs(aD - texLB.Load(int3(clamp(q + int2(0, 1), int2(0, 0), lim), 0)))
                      + abs(aU - texLB.Load(int3(clamp(q - int2(0, 1), int2(0, 0), lim), 0)));
            float cost = sad + 0.0004 * float(abs(gx) + abs(gy));
            if (cost < bestCost) { bestCost = cost; bestG = int2(gx, gy); }
        }
    }
    outMV[id.xy] = float2(bestG) * scale_fc;
}

// ---------------------------------------------------------------- 粗流引导的细层精搜索（v1.1.3）
// texLA/texLB = 光流尺度亮度，texCand(t2) = 平滑后的粗层光流（粗网格尺寸，单位=光流像素）。
// p1.zw = (1/flow_w, 1/flow_h)，p3.x = 朝向粗流的 L1 正则权重。
[numthreads(8, 8, 1)]
void cs_flow_refine(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outMV.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    uint lw, lh;
    texLA.GetDimensions(lw, lh);
    int2 lim = int2((int)lw - 1, (int)lh - 1);

    int2 pa = clamp(int2(id.xy), int2(0, 0), lim);
    float a0 = texLA.Load(int3(pa, 0));
    float aR = texLA.Load(int3(clamp(pa + int2(2, 0), int2(0, 0), lim), 0));
    float aL = texLA.Load(int3(clamp(pa + int2(-2, 0), int2(0, 0), lim), 0));
    float aD = texLA.Load(int3(clamp(pa + int2(0, 2), int2(0, 0), lim), 0));
    float aU = texLA.Load(int3(clamp(pa + int2(0, -2), int2(0, 0), lim), 0));

#if defined(REFINE_R)
    const int R = REFINE_R;
#else
    const int R = 3;
#endif

    float2 cFlow = texCand.SampleLevel(samp, (float2(id.xy) + 0.5) * p1.zw, 0);
    int2 base = int2(floor(cFlow + 0.5));
    float priorW = p3.x;

    float bestCost = 1e30;
    float bestSad = 1e30;
    int2 bestMV = base;
    [unroll] for (int dy = -R; dy <= R; ++dy)
    [unroll] for (int dx = -R; dx <= R; ++dx)
    {
        int2 cand = base + int2(dx, dy);
        float sad = flow_sad5(pa, cand, lim, a0, aR, aL, aD, aU);
        float2 dc = abs(float2(cand) - cFlow);
        float cost = sad + priorW * (dc.x + dc.y);
        if (cost < bestCost) { bestCost = cost; bestSad = sad; bestMV = cand; }
    }

    float cL = flow_sad5(pa, bestMV + int2(-1, 0), lim, a0, aR, aL, aD, aU);
    float cR = flow_sad5(pa, bestMV + int2(1, 0), lim, a0, aR, aL, aD, aU);
    float cU = flow_sad5(pa, bestMV + int2(0, -1), lim, a0, aR, aL, aD, aU);
    float cD = flow_sad5(pa, bestMV + int2(0, 1), lim, a0, aR, aL, aD, aU);
    float denx = cL - 2.0 * bestSad + cR;
    float deny = cU - 2.0 * bestSad + cD;
    float sx = denx > 1e-5 ? clamp(0.5 * (cL - cR) / denx, -0.5, 0.5) : 0.0;
    float sy = deny > 1e-5 ? clamp(0.5 * (cU - cD) / deny, -0.5, 0.5) : 0.0;
    outMV[id.xy] = float2(bestMV) + float2(sx, sy);
}

// ---------------------------------------------------------------- 3x3 中值平滑（去离群）
[numthreads(8, 8, 1)]
void cs_flow_smooth(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outMV.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    uint bw, bh;
    texCand.GetDimensions(bw, bh);
    int2 b = clamp(int2(id.xy), int2(0, 0), int2((int)bw - 1, (int)bh - 1));
    int x0 = max(b.x - 1, 0), x1 = b.x, x2 = min(b.x + 1, (int)bw - 1);
    int y0 = max(b.y - 1, 0), y1 = b.y, y2 = min(b.y + 1, (int)bh - 1);
    float2 m0 = texCand.Load(int3(x0, y0, 0)), m1 = texCand.Load(int3(x1, y0, 0)), m2 = texCand.Load(int3(x2, y0, 0));
    float2 m3 = texCand.Load(int3(x0, y1, 0)), m4 = texCand.Load(int3(x1, y1, 0)), m5 = texCand.Load(int3(x2, y1, 0));
    float2 m6 = texCand.Load(int3(x0, y2, 0)), m7 = texCand.Load(int3(x1, y2, 0)), m8 = texCand.Load(int3(x2, y2, 0));
    float xs[9] = { m0.x, m1.x, m2.x, m3.x, m4.x, m5.x, m6.x, m7.x, m8.x };
    float ys[9] = { m0.y, m1.y, m2.y, m3.y, m4.y, m5.y, m6.y, m7.y, m8.y };
    sort9(xs);
    sort9(ys);
    outMV[id.xy] = float2(xs[4], ys[4]);
}

// ---------------------------------------------------------------- 可分离 5-tap 盒式平滑（v1.1.2）
// 光流逐像素 argmin + 抛物线亚像素在 0.1~0.3 全分辨率像素尺度上逐像素抖动；
// bilinear warp 用这种场采样，每个输出像素的采样坐标都在小幅乱跳 → 合成帧带
// 高频"纹理抖动/噪点"（实测 warp 后 Laplacian 方差 42~47，真实帧 10）。
// 对光流场做 5x5 盒式平滑后 lapvar 回到 8~12（≈真实帧），warp 误差同step还略降。
// 方向由 p2.x 指定：1=水平，0=垂直；调用方按「水平→垂直」两趟 dispatch。
// 注：曾试过用 texLA 亮度做双边权重避免跨运动边界混合，但真实视频人脸/衣物
// 纹理的亮度差远超 σ，平滑几乎被关掉（mid Laplacian 比 0.78~1.44 → 1.9~2.5），
// 合成回归仅改善 0.07pp，已回退为纯 5-tap 盒式平均。
[numthreads(8, 8, 1)]
void cs_flow_blur(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outMV.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    uint sw, sh;
    texCand.GetDimensions(sw, sh);
    int2 lim = int2((int)sw - 1, (int)sh - 1);
    int2 c = clamp(int2(id.xy), int2(0, 0), lim);
    bool horiz = p2.x > 0.5;
    float2 acc = float2(0.0, 0.0);
    [unroll] for (int i = -2; i <= 2; ++i)
    {
        int2 q = horiz ? int2(c.x + i, c.y) : int2(c.x, c.y + i);
        q = clamp(q, int2(0, 0), lim);
        acc += texCand.Load(int3(q, 0));
    }
    outMV[id.xy] = acc * 0.2;
}

// ---------------------------------------------------------------- 显式遮挡 mask（双向流升级）
// 输入：texFP = A->B 前向流（t2），texBP = B->A 后向流（t3）。
// 输出 RG 两通道：R=A->B 遮挡置信度，G=B->A 遮挡置信度（0=一致，1=遮挡）。
// 在光流分辨率上逐对真实帧计算一次，供 cs_blend 按距离/置信度平滑采样：
//   - 往返一致性误差在全分辨率像素域比较，smoothstep(2px, 4px) 连续抬升为遮挡置信度，
//     不再像旧 blend 在 2px 处硬截断；
//   - 超出画面的投影直接记遮挡（误差哨兵 12px）；
//   - 仅明显高于正常估计噪声（多数 <2px）的误差进入 mask，避免全局平移时把
//     1px 级光流噪声误判成遮挡。
float2 occ_raw_at(int2 q, int2 lim, float2 invFlow, float flowToFull)
{
    int2 c = clamp(q, int2(0, 0), lim);
    float2 uvc = (float2(c) + 0.5) * invFlow;
    float2 res = float2(12.0, 12.0);

    // 前向：A 像素 c 的流 f 落到 B 的 c+f；检查 B->A 反向流是否把它送回 c。
    float2 f = texFP.Load(int3(c, 0));
    float2 uvB = uvc + f * invFlow;
    if (uvB.x >= 0.0 && uvB.x <= 1.0 && uvB.y >= 0.0 && uvB.y <= 1.0)
    {
        float2 bAt = texBP.SampleLevel(samp, uvB, 0);
        res.x = length(f + bAt) * flowToFull;
    }

    // 反向：B 像素 c 的反向流 b 落到 A 的 c+b；检查 A->B 前向流是否把它送回 c。
    float2 b = texBP.Load(int3(c, 0));
    float2 uvA = uvc + b * invFlow;
    if (uvA.x >= 0.0 && uvA.x <= 1.0 && uvA.y >= 0.0 && uvA.y <= 1.0)
    {
        float2 fAt = texFP.SampleLevel(samp, uvA, 0);
        res.y = length(b + fAt) * flowToFull;
    }
    return res;
}

[numthreads(8, 8, 1)]
void cs_occl_mask(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outOccl.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    float2 invFlow = float2(p0.y, p0.z); // 1/flow_w, 1/flow_h
    float flowToFull = p0.x;
    int2 lim = int2((int)w - 1, (int)h - 1);
    float2 raw = occ_raw_at(int2(id.xy), lim, invFlow, flowToFull);
    outOccl[id.xy] = smoothstep(2.0, 4.0, raw);
}

// ---------------------------------------------------------------- 遮挡 mask 预 Blur（v1.0.66）
// 旧版 cs_blend 在全分辨率逐合成帧做 5-tap 十字距离加权（中心 0.7、四邻 0.075）；
// 该加权只依赖光流网格，前移到光流分辨率每对真实帧一次，blend 单次采样即可，
// 每合成像素省 4 次全分辨率双线性采样。权重与旧版完全一致。
[numthreads(8, 8, 1)]
void cs_occl_blur(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outOccl.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    int2 lim = int2((int)w - 1, (int)h - 1);
    int2 c = int2(id.xy);
    float2 acc = texOccl.Load(int3(c, 0)) * 0.70;
    acc += texOccl.Load(int3(clamp(c + int2(1, 0), int2(0, 0), lim), 0)) * 0.075;
    acc += texOccl.Load(int3(clamp(c + int2(-1, 0), int2(0, 0), lim), 0)) * 0.075;
    acc += texOccl.Load(int3(clamp(c + int2(0, 1), int2(0, 0), lim), 0)) * 0.075;
    acc += texOccl.Load(int3(clamp(c + int2(0, -1), int2(0, 0), lim), 0)) * 0.075;
    outOccl[id.xy] = saturate(acc);
}

// ---------------------------------------------------------------- 统一双向 warp 合成核心（v1.1.3）
float2 cr_pair(float x, float invDim, out float w01)
{
    float i1 = floor(x);
    float f = x - i1;
    float f2 = f * f;
    float f3 = f2 * f;
    float w0 = -0.5 * f + f2 - 0.5 * f3;
    float w1 = 1.0 - 2.5 * f2 + 1.5 * f3;
    float w2 = 0.5 * f + 2.0 * f2 - 1.5 * f3;
    float w3 = -0.5 * f2 + 0.5 * f3;
    w01 = w0 + w1;
    float w23 = max(1.0 - w01, 1e-5);
    float u01 = (i1 - 1.0 + w1 / max(w01, 1e-5) + 0.5) * invDim;
    float u23 = (i1 + 1.0 + w3 / w23 + 0.5) * invDim;
    return float2(u01, u23);
}

float4 warp_sample_a(float2 uv)
{
    if (p2.w > 0.5)
        return texA.SampleLevel(samp, uv, 0);
    uint tw, th;
    texA.GetDimensions(tw, th);
    float2 dim = float2(tw, th);
    float2 pos = uv * dim - 0.5;
    float wx1, wy1;
    float2 ux = cr_pair(pos.x, p1.x, wx1);
    float2 uy = cr_pair(pos.y, p1.y, wy1);
    float wx2 = 1.0 - wx1, wy2 = 1.0 - wy1;
    float4 c00 = texA.SampleLevel(samp, float2(ux.x, uy.x), 0);
    float4 c10 = texA.SampleLevel(samp, float2(ux.y, uy.x), 0);
    float4 c01 = texA.SampleLevel(samp, float2(ux.x, uy.y), 0);
    float4 c11 = texA.SampleLevel(samp, float2(ux.y, uy.y), 0);
    return (c00 * wx1 + c10 * wx2) * wy1 + (c01 * wx1 + c11 * wx2) * wy2;
}

float4 warp_sample_b(float2 uv)
{
    if (p2.w > 0.5)
        return texB.SampleLevel(samp, uv, 0);
    uint tw, th;
    texB.GetDimensions(tw, th);
    float2 dim = float2(tw, th);
    float2 pos = uv * dim - 0.5;
    float wx1, wy1;
    float2 ux = cr_pair(pos.x, p1.x, wx1);
    float2 uy = cr_pair(pos.y, p1.y, wy1);
    float wx2 = 1.0 - wx1, wy2 = 1.0 - wy1;
    float4 c00 = texB.SampleLevel(samp, float2(ux.x, uy.x), 0);
    float4 c10 = texB.SampleLevel(samp, float2(ux.y, uy.x), 0);
    float4 c01 = texB.SampleLevel(samp, float2(ux.x, uy.y), 0);
    float4 c11 = texB.SampleLevel(samp, float2(ux.y, uy.y), 0);
    return (c00 * wx1 + c10 * wx2) * wy1 + (c01 * wx1 + c11 * wx2) * wy2;
}

float bounds_vis(float2 uv)
{
    float mx = min(uv.x, 1.0 - uv.x);
    float my = min(uv.y, 1.0 - uv.y);
    return saturate(smoothstep(0.0, 0.004, mx) * smoothstep(0.0, 0.004, my));
}

void blend_core(uint3 id)
{
    uint w, h;
    outRGBA.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;

    float t = saturate(p0.x);
    if (t <= 0.0001)
    {
        outRGBA[id.xy] = float4(texA.Load(int3(id.xy, 0)).rgb, 1.0);
        return;
    }
    if (t >= 0.9999)
    {
        outRGBA[id.xy] = float4(texB.Load(int3(id.xy, 0)).rgb, 1.0);
        return;
    }

    float2 uvp = (float2(id.xy) + 0.5) * p1.xy;
    float2 invFull = p1.xy;
    float flowToFull = p0.y;

    float2 mf = texFP.SampleLevel(samp, uvp, 0).xy * flowToFull;
    float2 mb = texBP.SampleLevel(samp, uvp, 0).xy * flowToFull;
    float2 pA = uvp - mf * invFull * t;
    float2 pB = uvp - mb * invFull * (1.0 - t);
    [unroll] for (int it = 0; it < 3; ++it)
    {
        mf = texFP.SampleLevel(samp, pA, 0).xy * flowToFull;
        mb = texBP.SampleLevel(samp, pB, 0).xy * flowToFull;
        pA = uvp - mf * invFull * t;
        pB = uvp - mb * invFull * (1.0 - t);
    }

    float3 cA0 = texA.Load(int3(id.xy, 0)).rgb;
    float3 cB0 = texB.Load(int3(id.xy, 0)).rgb;
    float3 cA = warp_sample_a(pA).rgb;
    float3 cB = warp_sample_b(pB).rgb;

    const float3 LUM = float3(0.2126, 0.7152, 0.0722);
    float diffAB = abs(dot(cA0 - cB0, LUM));
    float staticness = 1.0 - smoothstep(p3.y, p3.z, diffAB);

    float2 fA = texFP.SampleLevel(samp, pA, 0).xy * flowToFull;
    float2 bAt = texBP.SampleLevel(samp, pA + fA * invFull, 0).xy * flowToFull;
    float errF = length(fA + bAt);

    float2 bB = texBP.SampleLevel(samp, pB, 0).xy * flowToFull;
    float2 fAt = texFP.SampleLevel(samp, pB + bB * invFull, 0).xy * flowToFull;
    float errB = length(bB + fAt);

    float relA = (1.0 - smoothstep(p2.x, p2.y, errF)) * bounds_vis(pA);
    float relB = (1.0 - smoothstep(p2.x, p2.y, errB)) * bounds_vis(pB);

    float wa0 = (1.0 - t) * (0.03 + 0.97 * relA);
    float wb0 = t * (0.03 + 0.97 * relB);
    float uA = wa0 / max(wa0 + wb0, 1e-6);
    float cdiffW = abs(dot(cA - cB, LUM));
    float sp = max(p2.z, 0.25) + p3.x * smoothstep(0.03, 0.18, cdiffW);
    float aP = pow(max(uA, 1e-4), sp);
    float bP = pow(max(1.0 - uA, 1e-4), sp);
    float wA = aP / max(aP + bP, 1e-8);

    float3 cWarp = cA * wA + cB * (1.0 - wA);
    float3 cLin = lerp(cA0, cB0, t);
    float3 outc = lerp(cWarp, cLin, staticness);
    outRGBA[id.xy] = float4(saturate(outc), 1.0);
}


// ---------------- v1.1.3 高质量双向 warp 合成核（纯 Catmull-Rom + 局部空间一致性权重）----------------
// 物理设计（离线 Ground-Truth 基准验证）：
// 1) 不做叠化回混（staticness 混 cross-dissolve 是涂抹感的根源），不做静态阈值贴原帧；
// 2) 2 次定点迭代后向采样：pA = X - t*mf(pA), pB = X - (1-t)*mb(pB)，Catmull-Rom 4-tap 采样；
// 3) 局部空间一致性权重：比较 warp 后亮度与源邻域 3x3 中值亮度的局部细节残差 ra/rb，
//    仅对局部失配的一侧轻微降权，保持光流正确区域的原始纹理锐度。
Texture2D<float4> texRGB_A : register(t8);
Texture2D<float4> texRGB_B : register(t9);
Texture2D<float2> texMF   : register(t10);
Texture2D<float2> texMB   : register(t11);

float keys_a075_w0(float f)
{
    return -0.75 * f + 1.5 * f * f - 0.75 * f * f * f;
}
void keys_a075_4(float f, out float w0, out float w1, out float w2, out float w3)
{
    float f2 = f * f, f3 = f2 * f;
    w0 = -0.75 * (f - 2.0 * f2 + f3);
    w1 = 1.25 * f3 - 2.25 * f2 + 1.0;
    w2 = -1.25 * f3 + 1.5 * f2 + 0.75 * f;
    w3 = 1.0 - w0 - w1 - w2;
}

// Exact 16-tap Catmull-Rom/Keys (a=-0.75, identical to OpenCV INTER_CUBIC) with BORDER_REPLICATE.
// Negative lobes are summed directly in registers (2-tap bilinear merge cannot represent negative weights).
float4 warp_cr16_tex(float2 pixelPos, bool is_a)
{
    uint tw, th;
    if (is_a) { texRGB_A.GetDimensions(tw, th); }
    else      { texRGB_B.GetDimensions(tw, th); }
    int2 lim = int2((int)tw - 1, (int)th - 1);
    float ix_f = floor(pixelPos.x);
    float iy_f = floor(pixelPos.y);
    float fx = pixelPos.x - ix_f;
    float fy = pixelPos.y - iy_f;
    int ix = (int)ix_f;
    int iy = (int)iy_f;
    float wx0, wx1, wx2, wx3, wy0, wy1, wy2, wy3;
    keys_a075_4(fx, wx0, wx1, wx2, wx3);
    keys_a075_4(fy, wy0, wy1, wy2, wy3);
    float wx[4] = { wx0, wx1, wx2, wx3 };
    float wy[4] = { wy0, wy1, wy2, wy3 };
    float4 acc = float4(0.0, 0.0, 0.0, 0.0);
    [unroll] for (int j = 0; j < 4; ++j)
    {
        int yy = clamp(iy + j - 1, 0, lim.y);
        float4 row = float4(0.0, 0.0, 0.0, 0.0);
        [unroll] for (int i = 0; i < 4; ++i)
        {
            int xx = clamp(ix + i - 1, 0, lim.x);
            if (is_a) { row += wx[i] * texRGB_A.Load(int3(xx, yy, 0)); }
            else      { row += wx[i] * texRGB_B.Load(int3(xx, yy, 0)); }
        }
        acc += wy[j] * row;
    }
    return acc;
}

// v1.1.4 抗重采样模糊与防过冲合成采样核（16-tap CR a=-0.75 + 光滑相位聚拢 + 2x2 局部极值钳制）：
// 1) 光滑相位聚拢：g(f) = f - a*sin(2*pi*f)。a=0.07 时 g'(f) > 0 严格单调、周期连续无接缝（绝不折叠或产生跳变波纹），
//    使跨边缘过渡更陡、采样点向原像素中心聚拢，减少亚像素重采样把硬边展宽成中间灰过渡带（涂抹感与重影指标的共同来源）。
// 2) 16-tap Keys(a=-0.75) Catmull-Rom 保持高频纹理锐度（不退化为双线性涂抹）。
// 3) 2x2 直接邻域极值钳制（Anti-ringing）：将插值结果约束在包围采样的 4 个原像素 min/max 内，
//    消除 CR 负瓣过冲（overshoot/undershoot）产生的假亮边、假暗边与光晕灰边。
float4 warp_cr16_clean_tex(float2 pixelPos, bool is_a, float phase_a)
{
    uint tw, th;
    if (is_a) { texRGB_A.GetDimensions(tw, th); } else { texRGB_B.GetDimensions(tw, th); }
    int2 lim = int2((int)tw - 1, (int)th - 1);
    float2 pp = pixelPos;
    if (phase_a > 0.0) {
        float fx0 = pixelPos.x - floor(pixelPos.x);
        float fy0 = pixelPos.y - floor(pixelPos.y);
        pp.x = floor(pixelPos.x) + (fx0 - phase_a * sin(6.28318530718 * fx0));
        pp.y = floor(pixelPos.y) + (fy0 - phase_a * sin(6.28318530718 * fy0));
    }
    float ix_f = floor(pp.x);
    float iy_f = floor(pp.y);
    float fx = pp.x - ix_f;
    float fy = pp.y - iy_f;
    int ix = (int)ix_f;
    int iy = (int)iy_f;
    float wx0, wx1, wx2, wx3, wy0, wy1, wy2, wy3;
    keys_a075_4(fx, wx0, wx1, wx2, wx3);
    keys_a075_4(fy, wy0, wy1, wy2, wy3);
    float wx[4] = { wx0, wx1, wx2, wx3 };
    float wy[4] = { wy0, wy1, wy2, wy3 };
    float4 acc = float4(0.0, 0.0, 0.0, 0.0);
    [unroll] for (int j = 0; j < 4; ++j) {
        int yy = clamp(iy + j - 1, 0, lim.y);
        float4 row = float4(0.0, 0.0, 0.0, 0.0);
        [unroll] for (int i = 0; i < 4; ++i) {
            int xx = clamp(ix + i - 1, 0, lim.x);
            if (is_a) row += wx[i] * texRGB_A.Load(int3(xx, yy, 0));
            else      row += wx[i] * texRGB_B.Load(int3(xx, yy, 0));
        }
        acc += wy[j] * row;
    }
    float4 c00 = is_a ? texRGB_A.Load(int3(clamp(ix, 0, lim.x), clamp(iy, 0, lim.y), 0)) : texRGB_B.Load(int3(clamp(ix, 0, lim.x), clamp(iy, 0, lim.y), 0));
    float4 c10 = is_a ? texRGB_A.Load(int3(clamp(ix+1, 0, lim.x), clamp(iy, 0, lim.y), 0)) : texRGB_B.Load(int3(clamp(ix+1, 0, lim.x), clamp(iy, 0, lim.y), 0));
    float4 c01 = is_a ? texRGB_A.Load(int3(clamp(ix, 0, lim.x), clamp(iy+1, 0, lim.y), 0)) : texRGB_B.Load(int3(clamp(ix, 0, lim.x), clamp(iy+1, 0, lim.y), 0));
    float4 c11 = is_a ? texRGB_A.Load(int3(clamp(ix+1, 0, lim.x), clamp(iy+1, 0, lim.y), 0)) : texRGB_B.Load(int3(clamp(ix+1, 0, lim.x), clamp(iy+1, 0, lim.y), 0));
    float4 mn = min(min(c00, c10), min(c01, c11));
    float4 mx = max(max(c00, c10), max(c01, c11));
    acc = clamp(acc, mn, mx);
    return acc;
}

void blend_v3(uint3 id)
{
    uint w, h;
    outRGBA.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    float t = saturate(p0.x);
    const float3 LUM = float3(0.2126, 0.7152, 0.0722);
    if (t <= 0.0001)
    {
        outRGBA[id.xy] = float4(texRGB_A.Load(int3(id.xy, 0)).rgb, 1.0);
        return;
    }
    if (t >= 0.9999)
    {
        outRGBA[id.xy] = float4(texRGB_B.Load(int3(id.xy, 0)).rgb, 1.0);
        return;
    }

    uint fwx, fhy;
    texMF.GetDimensions(fwx, fhy);
    float2 flowToFull = float2((float)w / (float)fwx, (float)h / (float)fhy);
    float2 invFull = float2(1.0 / (float)w, 1.0 / (float)h);
    float2 X = float2(id.xy);
    float2 pA, pB;
    // v1.1.3 波纹/涂抹根治：反向采样不动点 p = X - t*m(p) 的阻尼欠松弛求解。
    // 旧版以 p=X（假设零位移，而大运动段实际位移 80~100px）起步做 2 次无阻尼迭代，
    // 在非均匀流场（局部速度梯度发散、雅可比折叠）下振荡，相邻像素跳到不同振荡分支
    // 造成源点跳变裂缝与映射折叠（蕾丝出现细亮线/岩石裂纹）。
    // 这里改为：初值先取输出位置 X 处的运动补偿落点 X - t*m(X)，再以 omega=0.3 阻尼
    // 欠松弛迭代 8 次收敛到连续采样坐标；在光滑流场区收敛解与精确解一致，不损失清晰度。
    const float FP_OMEGA = 0.3;
    const int FP_ITERS = 8;
    float2 mA0 = texMF.SampleLevel(samp, (X + 0.5) * invFull, 0).xy * flowToFull;
    float2 mB0 = texMB.SampleLevel(samp, (X + 0.5) * invFull, 0).xy * flowToFull;
    pA = X - t * mA0;
    pB = X - (1.0 - t) * mB0;
    [loop] for (int it = 0; it < FP_ITERS; ++it)
    {
        float2 mA = texMF.SampleLevel(samp, (pA + 0.5) * invFull, 0).xy * flowToFull;
        float2 mB = texMB.SampleLevel(samp, (pB + 0.5) * invFull, 0).xy * flowToFull;
        pA = (1.0 - FP_OMEGA) * pA + FP_OMEGA * (X - t * mA);
        pB = (1.0 - FP_OMEGA) * pB + FP_OMEGA * (X - (1.0 - t) * mB);
    }

    // 正式合成采样：相位聚拢 + CR 锐度 + Anti-ringing 防过冲（p3.w = RUSTDY_SYN_PHASE_A，默认 0.07）
    float phase_a = clamp(p3.w, 0.0, 0.15);
    float3 cA = warp_cr16_clean_tex(pA, true, phase_a).rgb;
    float3 cB = warp_cr16_clean_tex(pB, false, phase_a).rgb;
    float ga = dot(cA, LUM);
    float gb = dot(cB, LUM);

    // Local consistency: compare warped luma with 3x3 median of warped-luma neighborhood
    // (matches proto_v3.py make_syn: med = medianBlur(warp_luma, 3)).
    float va[9];
    float vb[9];
    va[0] = dot(texRGB_A.SampleLevel(samp, (pA + float2(-1.0, -1.0) + 0.5) * invFull, 0).rgb, LUM);
    va[1] = dot(texRGB_A.SampleLevel(samp, (pA + float2( 0.0, -1.0) + 0.5) * invFull, 0).rgb, LUM);
    va[2] = dot(texRGB_A.SampleLevel(samp, (pA + float2( 1.0, -1.0) + 0.5) * invFull, 0).rgb, LUM);
    va[3] = dot(texRGB_A.SampleLevel(samp, (pA + float2(-1.0,  0.0) + 0.5) * invFull, 0).rgb, LUM);
    va[4] = ga;
    va[5] = dot(texRGB_A.SampleLevel(samp, (pA + float2( 1.0,  0.0) + 0.5) * invFull, 0).rgb, LUM);
    va[6] = dot(texRGB_A.SampleLevel(samp, (pA + float2(-1.0,  1.0) + 0.5) * invFull, 0).rgb, LUM);
    va[7] = dot(texRGB_A.SampleLevel(samp, (pA + float2( 0.0,  1.0) + 0.5) * invFull, 0).rgb, LUM);
    va[8] = dot(texRGB_A.SampleLevel(samp, (pA + float2( 1.0,  1.0) + 0.5) * invFull, 0).rgb, LUM);

    vb[0] = dot(texRGB_B.SampleLevel(samp, (pB + float2(-1.0, -1.0) + 0.5) * invFull, 0).rgb, LUM);
    vb[1] = dot(texRGB_B.SampleLevel(samp, (pB + float2( 0.0, -1.0) + 0.5) * invFull, 0).rgb, LUM);
    vb[2] = dot(texRGB_B.SampleLevel(samp, (pB + float2( 1.0, -1.0) + 0.5) * invFull, 0).rgb, LUM);
    vb[3] = dot(texRGB_B.SampleLevel(samp, (pB + float2(-1.0,  0.0) + 0.5) * invFull, 0).rgb, LUM);
    vb[4] = gb;
    vb[5] = dot(texRGB_B.SampleLevel(samp, (pB + float2( 1.0,  0.0) + 0.5) * invFull, 0).rgb, LUM);
    vb[6] = dot(texRGB_B.SampleLevel(samp, (pB + float2(-1.0,  1.0) + 0.5) * invFull, 0).rgb, LUM);
    vb[7] = dot(texRGB_B.SampleLevel(samp, (pB + float2( 0.0,  1.0) + 0.5) * invFull, 0).rgb, LUM);
    vb[8] = dot(texRGB_B.SampleLevel(samp, (pB + float2( 1.0,  1.0) + 0.5) * invFull, 0).rgb, LUM);
    sort9(va);
    sort9(vb);
    float ra = abs(ga - va[4]);
    float rb = abs(gb - vb[4]);
    float k = clamp((rb - ra) * 20.0, -1.0, 1.0); // thr = 0.05
    float wA = (1.0 - t) * (1.0 + 2.0 * max(k, 0.0));
    float wB = t * (1.0 + 2.0 * max(-k, 0.0));
    float3 outc;
    // v1.1.5 轨迹一致性权重：ktr=saturate(p3.x) 为回退强度（默认 0.90，配合纯像素端点采样），
    // p2.x/p2.y 为 0..1 亮度域终点残差阈值（默认 0.05/0.18，约 13~46 灰阶）。
    // 端点残差改用 Load 取整数像素真实颜色（round 到最近像素中心），不再用双线性 SampleLevel：
    // 双线性在硬边缘把前景/背景混成中间色，虚增残差导致误罚正确轨迹、混出既非 A 也非 B 的第三种颜色（重影）。
    // ktr=0.90 避免纯像素残差下过度单边押注；回退目标是另一路运动补偿后的清晰 warp 颜色 cA/cB，不做原位叠化。
    float ktr = saturate(p3.x);
    if (ktr > 1e-4) {
        float2 mA_t = texMF.SampleLevel(samp, (pA + 0.5) * invFull, 0).xy * flowToFull;
        float2 mB_t = texMB.SampleLevel(samp, (pB + 0.5) * invFull, 0).xy * flowToFull;
        int2 lim_end = int2((int)w - 1, (int)h - 1);
        int2 endB = clamp(int2(round(pA + mA_t)), int2(0, 0), lim_end);
        int2 endA = clamp(int2(round(pB + mB_t)), int2(0, 0), lim_end);
        float3 cB_end = texRGB_B.Load(int3(endB, 0)).rgb;
        float3 cA_end = texRGB_A.Load(int3(endA, 0)).rgb;
        float eA = abs(ga - dot(cB_end, LUM));
        float eB = abs(gb - dot(cA_end, LUM));
        float trA = 1.0 - ktr * smoothstep(p2.x, p2.y, eA);
        float trB = 1.0 - ktr * smoothstep(p2.x, p2.y, eB);
        float wA2 = wA * trA;
        float wB2 = wB * trB;
        outc = (wA2 * cA + wB2 * cB) / max(wA2 + wB2, 1e-6);
    } else {
        outc = (wA * cA + wB * cB) / (wA + wB + 1e-8);
    }
    // v1.1.7 静态覆盖层保护（硬字幕/台标/静态 UI）：
    // v1.1.3 统一切到 blend_v3 后缺少静态保护，DIS 光流在硬字幕字形处误跟背景大运动，
    // 把字形整块拉偏、挖空换成背景或撕成半透明重影（表现为字幕“消散又出现抽搐”）。
    // 不能只按 A/B 原位差做全局 staticness（v1.1.3 前的旧做法）：连续亚像素/低频运动区
    // A/B 同位差也很小，直接叠化会把准确的运动补偿换成线性混合，interp-gt 暴降（38→29.6dB）。
    // 这里判定「静态覆盖层」同时满足三条，缺一不可：
    //   1) 原位 A/B 亮度差小（像素自身不动，p3.y..p3.z，默认 0.03..0.10）
    //   2) 3x3 邻域 A/B 均值差小（整字/整块铺开，非单点巧合；运动纹理的均值不同）
    //   3) 光流端点无法解释原位像素：B(X+mF)≈A(X) 与 A(X+mB)≈B(X) 的双线性残差都大
    //      （p4.x..p4.y，默认 0.06..0.16）。真实亚像素/周期运动纹理的光流能对上端点，
    //      残差小 → 不触发保护；字幕处光流指向背景落点，端点颜色对不上 → 触发。
    // 触发后回退原位 A/B 线性混合（静态内容与真实中间帧一致），按 protect 平滑过渡。
    {
        float3 cA0 = texRGB_A.Load(int3(id.xy, 0)).rgb;
        float3 cB0 = texRGB_B.Load(int3(id.xy, 0)).rgb;
        float yA0 = dot(cA0, LUM);
        float yB0 = dot(cB0, LUM);
        float rawAB = abs(yA0 - yB0);
        if (rawAB < p3.z)
        {
            int2 lim = int2((int)w - 1, (int)h - 1);
            float sumA = 0.0, sumB = 0.0;
            [unroll] for (int dy = -1; dy <= 1; ++dy)
            {
                [unroll] for (int dx = -1; dx <= 1; ++dx)
                {
                    int2 q = clamp(id.xy + int2(dx, dy), int2(0, 0), lim);
                    if (dx == 0 && dy == 0) { sumA += yA0; sumB += yB0; }
                    else
                    {
                        sumA += dot(texRGB_A.Load(int3(q, 0)).rgb, LUM);
                        sumB += dot(texRGB_B.Load(int3(q, 0)).rgb, LUM);
                    }
                }
            }
            float boxDiff = abs(sumA - sumB) * (1.0 / 9.0);
            float stRaw = 1.0 - smoothstep(p3.y, p3.z, rawAB);
            float stBox = 1.0 - smoothstep(p3.y, p3.z, boxDiff);
            float st = stRaw * stBox;
            if (st > 1e-4)
            {
                float2 pClampMax = float2((float)w - 1.0, (float)h - 1.0);
                float2 mF = texMF.SampleLevel(samp, (X + 0.5) * invFull, 0).xy * flowToFull;
                float2 mB = texMB.SampleLevel(samp, (X + 0.5) * invFull, 0).xy * flowToFull;
                float2 posB = clamp(X + mF, float2(0.0, 0.0), pClampMax);
                float2 posA = clamp(X + mB, float2(0.0, 0.0), pClampMax);
                float yEndF = dot(texRGB_B.SampleLevel(samp, (posB + 0.5) * invFull, 0).rgb, LUM);
                float yEndB = dot(texRGB_A.SampleLevel(samp, (posA + 0.5) * invFull, 0).rgb, LUM);
                float eF = abs(yA0 - yEndF);
                float eB = abs(yB0 - yEndB);
                float er = smoothstep(p4.x, p4.y, max(eF, eB));
                float protect = st * er;
                if (protect > 1e-4)
                {
                    outc = lerp(outc, lerp(cA0, cB0, t), protect);
                }
            }
        }
    }
    outRGBA[id.xy] = float4(saturate(outc), 1.0);
}

[numthreads(8, 8, 1)]
void cs_blend(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    outRGBA.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;

    float t = saturate(p0.x);
    float2 uvp = (float2(id.xy) + 0.5) * p1.xy;
    float2 invFull = p1.xy;
    float  flowToFull = p0.y;

    // 端点精确返回真实帧（避免任何重采样/混合误差）
    if (t <= 0.0001)
    {
        outRGBA[id.xy] = float4(texA.Load(int3(id.xy, 0)).rgb, 1.0);
        return;
    }
    if (t >= 0.9999)
    {
        outRGBA[id.xy] = float4(texB.Load(int3(id.xy, 0)).rgb, 1.0);
        return;
    }

    float maxFlow = p0.z;

    // 反解源坐标：光流场定义在真实帧网格上，而输出像素在 A/B 中间时刻。
    // 旧版直接用输出像素 x 处的光流做 x - t*mf(x)（一阶近似）；运动大或空间变化
    // 明显时源坐标偏差 Δm 会逐对帧摆动，合成帧相对真实帧上下/左右偏移。
    // 这里在源坐标处重新采样光流迭代两次求 p = x - t*mf(p)，并让前后向流
    // 在对应点做一致性校验，减少双向 warp 错位造成的重影/上下抖动。
    float2 mf = texFP.SampleLevel(samp, uvp, 0).xy * flowToFull;
    float2 mb = texBP.SampleLevel(samp, uvp, 0).xy * flowToFull;
    float2 pA = uvp;
    float2 pB = uvp;
    [unroll] for (int it = 0; it < 2; ++it)
    {
        pA = uvp - mf * invFull * t;
        mf = texFP.SampleLevel(samp, pA, 0).xy * flowToFull;
        pB = uvp - mb * invFull * (1.0 - t);
        mb = texBP.SampleLevel(samp, pB, 0).xy * flowToFull;
    }
    pA = uvp - mf * invFull * t;
    pB = uvp - mb * invFull * (1.0 - t);

    bool fOk = length(mf) <= maxFlow;
    bool bOk = length(mb) <= maxFlow;

    // 对应点往返一致性：前向流在 A 源点 pA 指向 B；反向流在 B 源点 pB 指向 A
    float2 mbq = texBP.SampleLevel(samp, pA + mf * invFull, 0).xy * flowToFull;
    float  consF = length(mf + mbq);
    float2 mfq = texFP.SampleLevel(samp, pB + mb * invFull, 0).xy * flowToFull;
    float  consB = length(mb + mfq);

    // 固定且紧的往返一致性阈值（全分辨率像素）：
    // 旧版 sigma = maxFlow*0.25（1080p 时约 120px），等于几乎不拒绝任何错场，
    // 遮挡/去遮挡区的错误 warp 被直接混入 → 重影、扭曲。
    // 硬阈值置信度：往返误差 <1.5px 视为一致，>3px 才拒绝。
    // 旧版 exp(-cons/1.25) 在正常纹理 0.5~1px 误差处就把权重压到 0.4~0.7，
    // 导致 warp 混入大量线性 A/B 混合 → 高对比运动区出现双影（ghost 虚高）。
    float confF = fOk ? (1.0 - smoothstep(1.0, 2.0, consF)) : 0.0;
    float confB = bOk ? (1.0 - smoothstep(1.0, 2.0, consB)) : 0.0;

    float3 cA0 = texA.SampleLevel(samp, uvp, 0).rgb;
    float3 cB0 = texB.SampleLevel(samp, uvp, 0).rgb;

    // 静止区保护：两真实帧几乎没变的地方，合成帧应直接线性混合 A/B，
    // 不能用被邻近运动拖拽的 warp 结果（否则背景/字幕持续微抖）。
    const float3 LUM = float3(0.2126, 0.7152, 0.0722);
    float diffAB = abs(dot(cA0 - cB0, LUM));
    float staticness = 1.0 - smoothstep(0.012, 0.055, diffAB); // <3/255 全静态，>14/255 全动态

    // 光流约定：mf 满足 B(x+mf) ≈ A(x)；mb 满足 A(x+mb) ≈ B(x)。
    float3 cA = texA.SampleLevel(samp, pA, 0).rgb;
    float3 cB = texB.SampleLevel(samp, pB, 0).rgb;

    // 颜色一致性救援：快速平移时运动补偿后 A/B 端点颜色几乎相同，
    // 即使往返一致性误差略大也应信任 warp；错误光流/遮挡区两端颜色明显
    // 对不上，不能靠这项混过去。
    float matchW = 1.0 - smoothstep(0.015, 0.04, abs(dot(cA - cB, LUM)));

    float3 cLin = lerp(cA0, cB0, t);
    float3 outc;
    if (p0.w > 0.5)
    {
        // 双向流遮挡升级：显式遮挡 mask（已在光流分辨率预 Blur，v1.0.66）单次采样。
        // 预 Blur 权重与旧版逐像素 5-tap 完全一致（中心 0.7、四邻 0.075），
        // 遮挡边界软过渡行为不变，采样成本从 5 次降到 1 次。
        float2 occ = saturate(texOccl.SampleLevel(samp, uvp, 0).xy);

        // 方向性可见度：遮挡是一侧看不到的方向性失效，只抑制更遮挡的那一侧；
        // 两通道同时升高的对称误差多为光流估计噪声（尤其 fast_pan），不做抑制。
        // 方向差 0.4 死区内保持原权重，0.4~1.0 连续衰减，避免硬切换。
        float mvis = min(occ.x, occ.y);
        float2 ddir = max(float2(0.0, 0.0), occ - mvis);
        float visF = saturate(1.0 - max(0.0, ddir.x - 0.4) / 0.6);
        float visB = saturate(1.0 - max(0.0, ddir.y - 0.4) / 0.6);

        // 一致性置信度按 smoothstep 连续衰减；颜色救援项按可见度衰减，避免遮挡区被误救。
        float softF = fOk ? (1.0 - smoothstep(1.0, 2.0, consF)) : 0.0;
        float softB = bOk ? (1.0 - smoothstep(1.0, 2.0, consB)) : 0.0;
        float rescue = matchW * 0.75;
        float supF = max(softF, fOk ? rescue : 0.0) * visF;
        float supB = max(softB, bOk ? rescue : 0.0) * visB;

        float wF2 = supF * (1.0 - t);
        float wB2 = supB * t;
        float wsum2 = wF2 + wB2;
        float3 cWarp2 = wsum2 > 1e-4 ? (cA * wF2 + cB * wB2) / wsum2 : cLin;
        // 可信方向独立于时间片权重：只要一侧一致且可见就保持 warp，遮挡两侧都失效时
        // 才平滑回退；静止区/字幕区仍由 staticness 强制线性保护。
        // v1.0.66：仅在「双侧都低置信度」（max(sup)<0.15 全量、>0.5 完全不启用）
        // 的运动区把回退目标从线性 A/B 混合改为更近的真实帧。线性混合在运动边缘
        // 同时保留 A/B 两个轮廓，正是 ghost 指标（S 与 A/B 都差 >32/255）与肉眼
        // 双影的直接来源；回退到更近真实帧等价于该局部按源帧率保持，高输出帧率下
        // 步进远不如双影显眼。部分置信度（0.15~0.5 过渡带以上）保持旧线性回退：
        // 实测高置信度窄带内改回退目标会把个别像素推过 ghost 判定线（fast_pan +5%）。
        // 静止区（staticness→1）回退目标仍是 cLin，行为与旧版逐位一致；
        // 遮挡开关关闭分支不受影响。
        float conf2 = saturate(max(supF, supB)) * (1.0 - staticness);
        float motion = 1.0 - staticness;
        float lowConf = 1.0 - smoothstep(0.15, 0.5, saturate(max(supF, supB)));
        float3 cNear = t < 0.5 ? cA0 : cB0;
        float3 cFall = lerp(cLin, cNear, motion * lowConf);
        outc = lerp(cFall, cWarp2, conf2);
    }
    else
    {
        // v1.0.60 原路径（开关关闭时 bit-level 回退）。
        confF = max(confF, fOk ? matchW * 0.75 : 0.0);
        confB = max(confB, bOk ? matchW * 0.75 : 0.0);

        float wF = confF * (1.0 - t);
        float wB = confB * t;
        float wsum = wF + wB;

        // 按显示域（sRGB 编码值）直接混合：
        // 1) 与真实帧的重影/抖动指标口径一致（指标也是按 8-bit 编码值比较）；
        // 2) 线性光插值会把中间亮度整体抬高，在中等对比度边缘（Δ≈80/255）产生
        //    两端都差 >32/255 的“发亮边”，肉眼看就是边缘闪/重影；实测该转换使
        //    static_bg_person ghost 从 3.6% 升到 4.3% 量级，而 sRGB 域与理想亚像素
        //    双线性中间帧一致（约 1.5%）。
        float3 cWarp = wsum > 1e-4 ? (cA * wF + cB * wB) / wsum : cLin;

        // 置信度用 max：t 接近端点时权重本就变小，用 sum 会误判成"不可信"
        float conf = saturate(max(wF, wB) * 2.0);
        conf *= (1.0 - staticness);
        outc = lerp(cLin, cWarp, conf);
    }
    outRGBA[id.xy] = float4(saturate(outc), 1.0);
}

[numthreads(8, 8, 1)]
void cs_blend_q(uint3 id : SV_DispatchThreadID)
{
    blend_v3(id);
}

// ---------------------------------------------------------------- 场景切换检测（运动补偿残差）
// 不能用原始 |A-B|：快速横摇时 |A-B| 同样很大，会在最需要插帧时误判切镜。
// 用前向光流把 B 反向补偿回 A，再看残差；|mv| 达到搜索上限的点跳过判决。
// v1.1.1：outCut 是 4 元 R32_UINT：
//   [0] = sum(min(原始帧差, 运动补偿残差) * 1024)  —— 切镜分数（旧口径不变）
//   [1] = 像素数
//   [2] = sum(原始帧差 * 1024)                    —— 光流可靠性分母
//   [3] = sum(前向 warp 残差 |A(x) - B(x+mv)| * 1024) —— 光流可靠性分子
// 光流可靠性 ratio = [3] / [2]（即“补偿后残差 / 原始帧差”，越接近 1 越不可信）：
//   正常运动：warp 解释掉大部分帧差 → ratio 0.3~0.7；
//   快速运动但光流追不上（位移超出 ±R 预测邻域，mv 是错场）→ 残余≈原始帧差、ratio→1，
//   此时合成帧必然撕碎涂抹，调用方应跳过本对合成、回退真实帧。
RWTexture2D<uint> outCut : register(u0);

[numthreads(32, 32, 1)]
void cs_cut(uint3 gid : SV_GroupID, uint gi : SV_GroupIndex)
{
    uint lw, lh;
    texLA.GetDimensions(lw, lh);
    uint2 t0 = uint2(gi % 32u, gi / 32u);
    float acc = 0.0;
    float accRaw = 0.0;
    float accComp = 0.0;
    uint cnt = 0;
    [loop] for (uint y = t0.y; y < lh; y += 32)
    {
        [loop] for (uint x = t0.x; x < lw; x += 32)
        {
            int2 p = int2(x, y);
            // 切镜判据 = min(原始帧差, 运动补偿后残差)
            //
            // 两个信号各有盲区：
            //   * 原始帧差：同场景快速横摇时同样很大 -> 会误判切镜
            //   * 补偿后残差：大半径搜索能把无关内容也"匹配"上 -> 会漏判切镜
            //
            // 取二者较小值：同场景快速运动时补偿残差小 -> 不误判；
            // 跨镜头时原始帧差很大且补偿也匹配不上 -> 两者都大 -> 正确判定。
            float aL = texLA.Load(int3(p, 0));
            float raw = abs(aL - texLB.Load(int3(p, 0)));
            float rawOrig = raw;
            float compAll = rawOrig; // 光流可靠性分子：默认按未补偿（|mv| 过大）
            float2 mv = texFP.Load(int3(p, 0));
            // 运动补偿残差：位移在可信搜索范围内，且前后向光流往返一致（<=2 流像素）才信任补偿。
            // 跨镜头时随机流往返不一致 → 保留原始帧差，避免把无关画面误匹配成低残差而漏判切镜
            // （合成自检同场景 3.1、跨镜头 28.5，阈值 16 可清晰区分）。
            float2 invFlow = float2(1.0 / (float)lw, 1.0 / (float)lh);
            {
                float2 uvq = (float2(p) + 0.5 + mv) * invFlow;
                float comp = abs(aL - texLB.SampleLevel(samp, uvq, 0));
                compAll = comp;
                if (dot(mv, mv) <= 32.0 * 32.0)
                {
                    float2 mb = texCutBP.SampleLevel(samp, uvq, 0);
                    if (length(mv + mb) <= 2.0)
                    {
                        raw = min(raw, comp);
                    }
                }
            }
            acc += raw;
            accRaw += rawOrig;
            accComp += compAll;
            cnt++;
        }
    }
    if (cnt > 0)
    {
        InterlockedAdd(outCut[uint2(0, 0)], (uint)(acc * 1024.0 + 0.5));
        InterlockedAdd(outCut[uint2(1, 0)], cnt);
        InterlockedAdd(outCut[uint2(2, 0)], (uint)(accRaw * 1024.0 + 0.5));
        InterlockedAdd(outCut[uint2(3, 0)], (uint)(accComp * 1024.0 + 0.5));
    }
}

// ---------------------------------------------------------------- 预检：低开销缩略帧差（静止/重复帧跳过）
// 在光流分辨率亮度图上均匀取 32x18=576 个采样点，算平均 |A-B|（0..255 亮度域）。
// 结果写 outDiff[0] = sum*1024（每点），outDiff[1] = 样本数；CPU 用 DO_NOT_WAIT 懒读回，
// 不会同步阻塞渲染线程。用于决定“这一对帧几乎没动，不值得算双向光流/合成”。
Texture2D<float> texDLA : register(t0);
Texture2D<float> texDLB : register(t1);
RWTexture2D<uint> outDiff : register(u0);

[numthreads(32, 32, 1)]
void cs_diff(uint3 gid : SV_GroupID, uint gi : SV_GroupIndex)
{
    // 固定 32x18 采样网格（576 个点），其余线程直接退出。
    if (gi >= 576u) return;
    uint lw, lh;
    texDLA.GetDimensions(lw, lh);
    uint sx = gi % 32u;
    uint sy = gi / 32u;
    float2 uv = (float2(sx, sy) + 0.5) / float2(32.0, 18.0);
    int2 p = int2(uv * float2((float)lw, (float)lh));
    p.x = clamp(p.x, 0, (int)lw - 1);
    p.y = clamp(p.y, 0, (int)lh - 1);
    float d = abs(texDLA.Load(int3(p, 0)) - texDLB.Load(int3(p, 0))) * 255.0;
    InterlockedAdd(outDiff[uint2(0, 0)], (uint)(d * 1024.0 + 0.5));
    InterlockedAdd(outDiff[uint2(1, 0)], 1u);
}

// ---------------------------------------------------------------- 插帧画面抖动指标（2026-12-19 规格）
// 只在实际合成帧 S(t) 上与相邻真实帧 A/B 做统计，GPU 端原子累加，CPU 每 1 秒读回一次。
// outJit 布局（R32_UINT x 16）：
//  0 static_count   1 static_abs_sum   2 static_bad(>16)   3 subtitle_static_count
//  4 subtitle_abs   5 moving_count     6 ghost_count       7 flow_count
//  8 flow_grad_x64  9 flow_sudden     10 fb_bad_count     11 fb_err_x16
// 12 synth_frames  其余保留
Texture2D<float4> texS : register(t4);
RWTexture2D<uint> outJit : register(u0);

// 4) 光流场平滑度：相邻像素运动向量差均值 & 突变点占比（全分辨率像素单位）
// v1.0.66：逐像素采样口径与旧版完全一致（指标逐位可比），但原子累加改为
// 8x8 组内归约：每线程把贡献写入 groupshared，组内单线程求和后只做 3 次
// InterlockedAdd（整数加法满足交换律，总和与逐像素原子加逐位相同）。
// 原子操作量降 64 倍（1080p 每合成帧 ~3.2M → ~50k），消除计数器竞争。
groupshared uint gs_flow_cnt[64];
groupshared uint gs_flow_grad[64];
groupshared uint gs_flow_sudden[64];
[numthreads(8, 8, 1)]
void cs_jitter_flow(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex)
{
    uint fw, fh;
    texFP.GetDimensions(fw, fh);
    uint cnt = 0u, grad = 0u, sudden = 0u;
    if (id.x < fw && id.y < fh)
    {
        int2 p = int2(id.xy);
        int2 pr = int2(min(id.x + 1u, fw - 1u), id.y);
        int2 pd = int2(id.x, min(id.y + 1u, fh - 1u));
        float2 v  = texFP.Load(int3(p, 0))  * p0.y;
        float2 vr = texFP.Load(int3(pr, 0)) * p0.y;
        float2 vd = texFP.Load(int3(pd, 0)) * p0.y;
        float g = 0.5 * (length(v - vr) + length(v - vd));
        cnt = 1u;
        grad = (uint)(g * 64.0 + 0.5);
        sudden = g > 1.5 ? 1u : 0u;
    }
    gs_flow_cnt[gi] = cnt;
    gs_flow_grad[gi] = grad;
    gs_flow_sudden[gi] = sudden;
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0u)
    {
        uint sc = 0u, sg = 0u, ss = 0u;
        [unroll] for (int k = 0; k < 64; ++k)
        {
            sc += gs_flow_cnt[k];
            sg += gs_flow_grad[k];
            ss += gs_flow_sudden[k];
        }
        if (sc > 0u) InterlockedAdd(outJit[uint2(7, 0)], sc);
        if (sg > 0u) InterlockedAdd(outJit[uint2(8, 0)], sg);
        if (ss > 0u) InterlockedAdd(outJit[uint2(9, 0)], ss);
    }
    if (id.x == 0u && id.y == 0u) InterlockedAdd(outJit[uint2(12, 0)], 1u);
}

// 1)-3)、5)-6) 像素域统计：静止掩码 = |A-B| 亮度差 < 8/255。
// 固定点说明：abs_sum 按最近整数累加（步长已选到窗口内不溢出 32 位）；
// fb_err 用 x16，flow_smooth 用 x64。
// v1.0.66：逐样本口径不变，9 个计数器改为 8x8 组内归约（每组 9 次原子加，
// 原子操作量降 ~64 倍；整数加法交换律保证总和与旧版逐位相同）。
groupshared uint gs_jit[9][64];
[numthreads(8, 8, 1)]
void cs_jitter(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex)
{
    uint c0 = 0u, c1 = 0u, c2 = 0u, c3 = 0u, c4 = 0u, c5 = 0u, c6 = 0u, c7 = 0u, c8 = 0u;
    uint w, h;
    texA.GetDimensions(w, h);
    uint stride = max(1u, (uint)(p0.z + 0.5));
    int x = int(id.x * stride + stride / 2u);
    int y = int(id.y * stride + stride / 2u);
    if (x < (int)w && y < (int)h)
    {
        float3 a = texA.Load(int3(x, y, 0)).rgb;
        float3 b = texB.Load(int3(x, y, 0)).rgb;
        float3 s = texS.Load(int3(x, y, 0)).rgb;
        const float3 LUM = float3(0.2126, 0.7152, 0.0722);
        float ya = dot(a, LUM) * 255.0;
        float yb = dot(b, LUM) * 255.0;
        float ys = dot(s, LUM) * 255.0;
        float ea = abs(ys - ya);
        bool is_static = abs(ya - yb) < 8.0;

        if (is_static)
        {
            c0 = 1u;
            c1 = (uint)(ea + 0.5);
            if (ea > 16.0) c2 = 1u;
            float fx = (x + 0.5) / (float)w;
            float fy = (y + 0.5) / (float)h;
            bool corner = (fx < 0.15 || fx >= 0.85) && (fy < 0.15 || fy >= 0.85);
            bool sub = (fy >= 0.85) || corner;   // 底部 15% + 四角
            if (sub)
            {
                c3 = 1u;
                c4 = (uint)(ea + 0.5);
            }
        }
        else
        {
            c5 = 1u;
            float da = max(max(abs(s.r - a.r), abs(s.g - a.g)), abs(s.b - a.b)) * 255.0;
            float db = max(max(abs(s.r - b.r), abs(s.g - b.g)), abs(s.b - b.b)) * 255.0;
            if (da > 32.0 && db > 32.0) c6 = 1u;
        }

        // 6) 往返一致性：A->B 前向场 + 在 q=p+f 处采样的 B->A 后向场
        float2 uv = (float2(x, y) + 0.5) * p1.xy;
        float2 mf = texFP.SampleLevel(samp, uv, 0) * p0.y;
        float2 mbq = texBP.SampleLevel(samp, uv + mf * p1.xy, 0) * p0.y;
        float err = length(mf + mbq);
        c7 = (uint)(err * 16.0 + 0.5);
        if (err > 2.0) c8 = 1u;
    }
    gs_jit[0][gi] = c0; gs_jit[1][gi] = c1; gs_jit[2][gi] = c2;
    gs_jit[3][gi] = c3; gs_jit[4][gi] = c4; gs_jit[5][gi] = c5;
    gs_jit[6][gi] = c6; gs_jit[7][gi] = c7; gs_jit[8][gi] = c8;
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0u)
    {
        uint s0 = 0u, s1 = 0u, s2 = 0u, s3 = 0u, s4 = 0u, s5 = 0u, s6 = 0u, s7 = 0u, s8 = 0u;
        [unroll] for (int k = 0; k < 64; ++k)
        {
            s0 += gs_jit[0][k]; s1 += gs_jit[1][k]; s2 += gs_jit[2][k];
            s3 += gs_jit[3][k]; s4 += gs_jit[4][k]; s5 += gs_jit[5][k];
            s6 += gs_jit[6][k]; s7 += gs_jit[7][k]; s8 += gs_jit[8][k];
        }
        if (s0 > 0u) InterlockedAdd(outJit[uint2(0, 0)], s0);
        if (s1 > 0u) InterlockedAdd(outJit[uint2(1, 0)], s1);
        if (s2 > 0u) InterlockedAdd(outJit[uint2(2, 0)], s2);
        if (s3 > 0u) InterlockedAdd(outJit[uint2(3, 0)], s3);
        if (s4 > 0u) InterlockedAdd(outJit[uint2(4, 0)], s4);
        if (s5 > 0u) InterlockedAdd(outJit[uint2(5, 0)], s5);
        if (s6 > 0u) InterlockedAdd(outJit[uint2(6, 0)], s6);
        if (s7 > 0u) InterlockedAdd(outJit[uint2(11, 0)], s7);
        if (s8 > 0u) InterlockedAdd(outJit[uint2(10, 0)], s8);
    }
}




// ============================ v1.1.3 四层抗混叠金字塔块匹配光流 ============================
// 算法（对齐离线 Python 原型，四场景 Ground-Truth 全指标过线）：
// - 金字塔：pyrDown（5x5 高斯 (1,4,6,4,1)/16，BORDER_REPLICATE）逐级 2x 下采样 4 层，尺寸 (w+1)/2；
// - L3 粗层：全搜 ±5（121 候选），K=9 大窗口 SAD（打破周期纹理混叠的关键，K=7 在 24px 棋盘上会混叠），
//   亚像素抛物线拟合 + 3x3 中值；
// - L2/L1/L0：以上一层中值后的流场双线性上采样（乘尺寸比例）为先验中心，局部搜 ±2（25 候选），
//   K=5 SAD + 先验惩罚 pw*(|dx-cx|+|dy-cy|)（pw=0.001）+ 纯 SAD 抛物线亚像素；L2/L1 后 3x3 中值，L0 后 3x3 中值写 dense。
// 性能：A 的 patch taps 在循环外预取进寄存器数组（全部常量下标，无 local memory 动态数组）；
//       亚像素直接复用对 argmin 邻域的 4 次 SAD，不在搜索循环内做额外邻域扫描。
Texture2D<float>  texPyrA : register(t5);
Texture2D<float>  texPyrB : register(t6);
Texture2D<float2> texFlowPrior : register(t7);

[numthreads(8, 8, 1)]
void cs_pyr_down(uint3 id : SV_DispatchThreadID)
{
    uint dw, dh, sw, sh;
    outLuma.GetDimensions(dw, dh);
    texPyrA.GetDimensions(sw, sh);
    if (id.x >= dw || id.y >= dh) return;
    const float kw[5] = {0.0625, 0.25, 0.375, 0.25, 0.0625};
    int2 lim = int2((int)sw - 1, (int)sh - 1);
    float acc = 0.0;
    [unroll] for (int ky = 0; ky < 5; ++ky)
    {
        int sy = clamp(2 * (int)id.y + ky - 2, 0, lim.y);
        [unroll] for (int kx = 0; kx < 5; ++kx)
        {
            int sx = clamp(2 * (int)id.x + kx - 2, 0, lim.x);
            acc += kw[ky] * kw[kx] * texPyrA.Load(int3(sx, sy, 0));
        }
    }
    outLuma[id.xy] = acc;
}

// ---- v3h: clean 1-barrier 40x40 shared B tile + pure-SH refine (zero inner branches) ----


// v1.1.3 L3 粗层全搜
groupshared float g_bc[48 * 48];
groupshared float g_ac[48 * 48];

#define BM_SAD81_BC(OUT_S, OX, OY) { \
    float _s0 = 0.0, _s1 = 0.0, _s2 = 0.0, _s3 = 0.0; \
    [unroll] for (int _ky = 0; _ky < 9; ++_ky) { \
        int _r = (gy + (OY) + 12 + _ky) * 48 + (gx + (OX) + 12); \
        [unroll] for (int _kx = 0; _kx < 9; ++_kx) { \
            float _v = abs(a9[_ky * 9 + _kx] - g_bc[_r + _kx]); \
            if ((_ky & 3) == 0) _s0 += _v; \
            else if ((_ky & 3) == 1) _s1 += _v; \
            else if ((_ky & 3) == 2) _s2 += _v; \
            else _s3 += _v; \
        } \
    } \
    OUT_S = ((_s0 + _s1) + (_s2 + _s3)) * (1.0 / 81.0); \
}

#define BM_S9C_BC(OUT_S, OX, OY) { \
    int _c = (gy + (OY) + 16) * 48 + (gx + (OX) + 16); \
    float _r0 = abs(a9c[0] - g_bc[_c - 196]) + abs(a9c[1] - g_bc[_c - 192]) + abs(a9c[2] - g_bc[_c - 188]); \
    float _r1 = abs(a9c[3] - g_bc[_c - 4]) + abs(a9c[4] - g_bc[_c]) + abs(a9c[5] - g_bc[_c + 4]); \
    float _r2 = abs(a9c[6] - g_bc[_c + 188]) + abs(a9c[7] - g_bc[_c + 192]) + abs(a9c[8] - g_bc[_c + 196]); \
    OUT_S = ((_r0 + _r1) + _r2) * (1.0 / 9.0); \
}

[numthreads(16, 16, 1)]
void cs_bm_coarse(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    uint ow, oh;
    outMV.GetDimensions(ow, oh);
    int2 tile0 = int2((int)gid.x * 16, (int)gid.y * 16);
    int2 pos = tile0 + int2((int)gtid.x, (int)gtid.y);
    uint lw, lh;
    texPyrA.GetDimensions(lw, lh);
    int2 limA = int2((int)lw - 1, (int)lh - 1);
    int2 b0 = tile0 - int2(16, 16);
    bool fast_b = (b0.x >= 0 && b0.y >= 0 && b0.x + 47 < (int)lw && b0.y + 47 < (int)lh);
    [loop] for (int ry = (int)gtid.y; ry < 48; ry += 16)
    {
        [loop] for (int rx = (int)gtid.x; rx < 48; rx += 16)
        {
            int bx = b0.x + rx, by = b0.y + ry;
            int idx = ry * 48 + rx;
            if (fast_b) {
                g_ac[idx] = texPyrA.Load(int3(bx, by, 0)).x;
                g_bc[idx] = texPyrB.Load(int3(bx, by, 0)).x;
            } else {
                int cx = clamp(bx, 0, limA.x), cy = clamp(by, 0, limA.y);
                g_ac[idx] = texPyrA.Load(int3(cx, cy, 0)).x;
                g_bc[idx] = texPyrB.Load(int3(cx, cy, 0)).x;
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if ((uint)pos.x >= ow || (uint)pos.y >= oh) return;

    int gx = pos.x - tile0.x, gy = pos.y - tile0.y;
    float a9[81];
    [unroll] for (int ay = 0; ay < 9; ++ay) {
        [unroll] for (int ax = 0; ax < 9; ++ax) {
            a9[ay * 9 + ax] = g_ac[(gy + ay + 12) * 48 + (gx + ax + 12)];
        }
    }

    float best_cost = 1e30;
    int best_ox = 0, best_oy = 0;
    [loop] for (int oy = -8; oy <= 8; oy += 2)
    {
        [loop] for (int ox = -8; ox <= 8; ox += 2)
        {
            float sad;
            BM_SAD81_BC(sad, ox, oy);
            if (sad < best_cost) { best_cost = sad; best_ox = ox; best_oy = oy; }
        }
    }
    int cox = best_ox, coy = best_oy;
    [loop] for (int oy = coy - 3; oy <= coy + 3; ++oy)
    {
        [loop] for (int ox = cox - 3; ox <= cox + 3; ++ox)
        {
            float sad;
            BM_SAD81_BC(sad, ox, oy);
            if (sad < best_cost) { best_cost = sad; best_ox = ox; best_oy = oy; }
        }
    }

    float a9c[9];
    [unroll] for (int cy = 0; cy < 3; ++cy)
        [unroll] for (int cx = 0; cx < 3; ++cx)
            a9c[cy * 3 + cx] = a9[(cy * 4) * 9 + (cx * 4)];
    float c0, cL, cR, cU, cD;
    BM_S9C_BC(c0, best_ox, best_oy);
    BM_S9C_BC(cL, best_ox - 1, best_oy);
    BM_S9C_BC(cR, best_ox + 1, best_oy);
    BM_S9C_BC(cU, best_ox, best_oy - 1);
    BM_S9C_BC(cD, best_ox, best_oy + 1);
    float dx_d = cL - 2.0 * c0 + cR, dy_d = cU - 2.0 * c0 + cD;
    float sx = dx_d > 1e-5 ? clamp(0.5 * (cL - cR) / max(dx_d, 1e-6), -0.5, 0.5) : 0.0;
    float sy = dy_d > 1e-5 ? clamp(0.5 * (cU - cD) / max(dy_d, 1e-6), -0.5, 0.5) : 0.0;
    // v1.1.3 定稿：纯 SAD 改善量硬门控（不乘比例缩放位移，避免非刚性拉伸；
    // 平坦弱纹理区 improv 微弱时归零，避免噪声被放大成大幅假位移）。
    // p3.y = improv 阈值（0..1 亮度域 9x9 patch 平均 SAD 改善量，默认 0.003 约合 0.77/255 灰阶）。
    float s_zero;
    BM_SAD81_BC(s_zero, 0, 0);
    float improv = s_zero - best_cost;
    bool keep = improv >= p3.y;
    float2 mv_out = keep ? float2((float)best_ox + sx, (float)best_oy + sy) : float2(0.0, 0.0);
    outMV[(uint2)pos] = mv_out;
}

groupshared float g_bt40[40 * 40];
groupshared float g_at[20 * 20];

float s9_ref(int gy, int gx, int drefx, int drefy, int ox, int oy)
{
    int ag = gy * 20 + gx;
    int b = (gy + drefy + oy + 9) * 40 + (gx + drefx + ox + 9);
    float r0 = abs(g_at[ag] - g_bt40[b]) + abs(g_at[ag + 2] - g_bt40[b + 2]) + abs(g_at[ag + 4] - g_bt40[b + 4]);
    float r1 = abs(g_at[ag + 40] - g_bt40[b + 80]) + abs(g_at[ag + 42] - g_bt40[b + 82]) + abs(g_at[ag + 44] - g_bt40[b + 84]);
    float r2 = abs(g_at[ag + 80] - g_bt40[b + 160]) + abs(g_at[ag + 82] - g_bt40[b + 162]) + abs(g_at[ag + 84] - g_bt40[b + 164]);
    return ((r0 + r1) + r2) * (1.0 / 9.0);
}

float s25_ref(int gy, int gx, int drefx, int drefy, int ox, int oy)
{
    int ag = gy * 20 + gx;
    int b = (gy + drefy + oy + 9) * 40 + (gx + drefx + ox + 9);
    float r0 = abs(g_at[ag] - g_bt40[b]) + abs(g_at[ag + 1] - g_bt40[b + 1]) + abs(g_at[ag + 2] - g_bt40[b + 2]) + abs(g_at[ag + 3] - g_bt40[b + 3]) + abs(g_at[ag + 4] - g_bt40[b + 4]);
    float r1 = abs(g_at[ag + 20] - g_bt40[b + 40]) + abs(g_at[ag + 21] - g_bt40[b + 41]) + abs(g_at[ag + 22] - g_bt40[b + 42]) + abs(g_at[ag + 23] - g_bt40[b + 43]) + abs(g_at[ag + 24] - g_bt40[b + 44]);
    float r2 = abs(g_at[ag + 40] - g_bt40[b + 80]) + abs(g_at[ag + 41] - g_bt40[b + 81]) + abs(g_at[ag + 42] - g_bt40[b + 82]) + abs(g_at[ag + 43] - g_bt40[b + 83]) + abs(g_at[ag + 44] - g_bt40[b + 84]);
    float r3 = abs(g_at[ag + 60] - g_bt40[b + 120]) + abs(g_at[ag + 61] - g_bt40[b + 121]) + abs(g_at[ag + 62] - g_bt40[b + 122]) + abs(g_at[ag + 63] - g_bt40[b + 123]) + abs(g_at[ag + 64] - g_bt40[b + 124]);
    float r4 = abs(g_at[ag + 80] - g_bt40[b + 160]) + abs(g_at[ag + 81] - g_bt40[b + 161]) + abs(g_at[ag + 82] - g_bt40[b + 162]) + abs(g_at[ag + 83] - g_bt40[b + 163]) + abs(g_at[ag + 84] - g_bt40[b + 164]);
    return (((r0 + r1) + (r2 + r3)) + r4) * 0.04;
}

float s_tex_s9(int gx, int gy, int posx, int posy, int icx0, int icy0, int ox, int oy, int limx, int limy)
{
    int ag = gy * 20 + gx;
    int bx = posx + icx0 + ox, by = posy + icy0 + oy;
    float r0 = abs(g_at[ag] - texPyrB.Load(int3(clamp(bx - 2, 0, limx), clamp(by - 2, 0, limy), 0)).x)
             + abs(g_at[ag + 2] - texPyrB.Load(int3(clamp(bx, 0, limx), clamp(by - 2, 0, limy), 0)).x)
             + abs(g_at[ag + 4] - texPyrB.Load(int3(clamp(bx + 2, 0, limx), clamp(by - 2, 0, limy), 0)).x);
    float r1 = abs(g_at[ag + 40] - texPyrB.Load(int3(clamp(bx - 2, 0, limx), clamp(by, 0, limy), 0)).x)
             + abs(g_at[ag + 42] - texPyrB.Load(int3(clamp(bx, 0, limx), clamp(by, 0, limy), 0)).x)
             + abs(g_at[ag + 44] - texPyrB.Load(int3(clamp(bx + 2, 0, limx), clamp(by, 0, limy), 0)).x);
    float r2 = abs(g_at[ag + 80] - texPyrB.Load(int3(clamp(bx - 2, 0, limx), clamp(by + 2, 0, limy), 0)).x)
             + abs(g_at[ag + 82] - texPyrB.Load(int3(clamp(bx, 0, limx), clamp(by + 2, 0, limy), 0)).x)
             + abs(g_at[ag + 84] - texPyrB.Load(int3(clamp(bx + 2, 0, limx), clamp(by + 2, 0, limy), 0)).x);
    return ((r0 + r1) + r2) * (1.0 / 9.0);
}

float s_tex_s25(int gx, int gy, int posx, int posy, int icx0, int icy0, int ox, int oy, int limx, int limy)
{
    int ag = gy * 20 + gx;
    int bx = posx + icx0 + ox, by = posy + icy0 + oy;
    float acc = 0.0;
    [unroll] for (int ky = -2; ky <= 2; ++ky)
    {
        int cy = clamp(by + ky, 0, limy);
        float r = abs(g_at[ag + (ky + 2) * 20] - texPyrB.Load(int3(clamp(bx - 2, 0, limx), cy, 0)).x)
                + abs(g_at[ag + (ky + 2) * 20 + 1] - texPyrB.Load(int3(clamp(bx - 1, 0, limx), cy, 0)).x)
                + abs(g_at[ag + (ky + 2) * 20 + 2] - texPyrB.Load(int3(clamp(bx, 0, limx), cy, 0)).x)
                + abs(g_at[ag + (ky + 2) * 20 + 3] - texPyrB.Load(int3(clamp(bx + 1, 0, limx), cy, 0)).x)
                + abs(g_at[ag + (ky + 2) * 20 + 4] - texPyrB.Load(int3(clamp(bx + 2, 0, limx), cy, 0)).x);
        acc += r;
    }
    return acc * 0.04;
}

[numthreads(16, 16, 1)]
void cs_bm_refine(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    uint ow, oh;
    outMV.GetDimensions(ow, oh);
    int2 tile0 = int2((int)gid.x * 16, (int)gid.y * 16);
    int2 pos = tile0 + int2((int)gtid.x, (int)gtid.y);
    uint lw, lh, pw, ph;
    texPyrA.GetDimensions(lw, lh);
    texFlowPrior.GetDimensions(pw, ph);
    uint rcx = min((uint)tile0.x + 8u, ow - 1u);
    uint rcy = min((uint)tile0.y + 8u, oh - 1u);
    float2 ruv = (float2((float)rcx, (float)rcy) + 0.5) * float2(1.0 / (float)ow, 1.0 / (float)oh);
    float2 rprior = texFlowPrior.SampleLevel(samp, ruv, 0).xy * float2((float)lw / (float)pw, (float)lh / (float)ph);
    int ircx0 = (int)floor(rprior.x + 0.5);
    int ircy0 = (int)floor(rprior.y + 0.5);
    int2 b0 = tile0 + int2(ircx0 - 11, ircy0 - 11);
    int2 a0 = tile0 - int2(2, 2);
    int2 limA = int2((int)lw - 1, (int)lh - 1);
    bool fast_b = (b0.x >= 0 && b0.y >= 0 && b0.x + 39 < (int)lw && b0.y + 39 < (int)lh);
    bool fast_a = (a0.x >= 0 && a0.y >= 0 && a0.x + 19 < (int)lw && a0.y + 19 < (int)lh);
    [loop] for (int ry = (int)gtid.y; ry < 40; ry += 16)
    {
        [loop] for (int rx = (int)gtid.x; rx < 40; rx += 16)
        {
            int bx = b0.x + rx, by = b0.y + ry;
            if (fast_b) g_bt40[ry * 40 + rx] = texPyrB.Load(int3(bx, by, 0)).x;
            else g_bt40[ry * 40 + rx] = texPyrB.Load(int3(clamp(bx, 0, limA.x), clamp(by, 0, limA.y), 0)).x;
        }
    }
    [loop] for (int ry = (int)gtid.y; ry < 20; ry += 16)
    {
        [loop] for (int rx = (int)gtid.x; rx < 20; rx += 16)
        {
            int ax = a0.x + rx, ay = a0.y + ry;
            if (fast_a) g_at[ry * 20 + rx] = texPyrA.Load(int3(ax, ay, 0)).x;
            else g_at[ry * 20 + rx] = texPyrA.Load(int3(clamp(ax, 0, limA.x), clamp(ay, 0, limA.y), 0)).x;
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if ((uint)pos.x >= ow || (uint)pos.y >= oh) return;

    float2 uv = (float2(pos) + 0.5) * float2(1.0 / (float)ow, 1.0 / (float)oh);
    float2 prior = texFlowPrior.SampleLevel(samp, uv, 0).xy * float2((float)lw / (float)pw, (float)lh / (float)ph);
    float cx = prior.x, cy = prior.y;
    float cx0 = floor(cx + 0.5), cy0 = floor(cy + 0.5);
    float prior_w = p2.z;
    int icx0 = (int)cx0, icy0 = (int)cy0;
    int drefx = icx0 - ircx0, drefy = icy0 - ircy0;
    int gx = pos.x - tile0.x, gy = pos.y - tile0.y;

    bool is_l0 = p2.w > 0.5;
    float best_cost = 1e30, best_dx = cx0, best_dy = cy0, sx = 0.0, sy = 0.0;

    if (abs(drefx) <= 6 && abs(drefy) <= 6)
    {
        float box = 0.0, boy = 0.0;
        if (is_l0)
        {
            [loop] for (int oy = -1; oy <= 1; ++oy)
            {
                [loop] for (int ox = -1; ox <= 1; ++ox)
                {
                    float s = s9_ref(gy, gx, drefx, drefy, ox, oy);
                    float dx = cx0 + (float)ox, dy = cy0 + (float)oy;
                    float cost = s + prior_w * (abs(dx - cx) + abs(dy - cy));
                    if (cost < best_cost) { best_cost = cost; box = (float)ox; boy = (float)oy; }
                }
            }
        }
        else
        {
            [loop] for (int oy = -2; oy <= 2; ++oy)
            {
                int xl = 2 - abs(oy);
                [loop] for (int ox = -xl; ox <= xl; ++ox)
                {
                    float s = s9_ref(gy, gx, drefx, drefy, ox, oy);
                    float dx = cx0 + (float)ox, dy = cy0 + (float)oy;
                    float cost = s + prior_w * (abs(dx - cx) + abs(dy - cy));
                    if (cost < best_cost) { best_cost = cost; box = (float)ox; boy = (float)oy; }
                }
            }
        }
        int bx0 = (int)box, by0 = (int)boy;
        float c0, cL, cR, cU, cD;
        if (is_l0)
        {
            c0 = s25_ref(gy, gx, drefx, drefy, bx0, by0);
            cL = s25_ref(gy, gx, drefx, drefy, bx0 - 1, by0);
            cR = s25_ref(gy, gx, drefx, drefy, bx0 + 1, by0);
            cU = s25_ref(gy, gx, drefx, drefy, bx0, by0 - 1);
            cD = s25_ref(gy, gx, drefx, drefy, bx0, by0 + 1);
        }
        else
        {
            c0 = s9_ref(gy, gx, drefx, drefy, bx0, by0);
            cL = s9_ref(gy, gx, drefx, drefy, bx0 - 1, by0);
            cR = s9_ref(gy, gx, drefx, drefy, bx0 + 1, by0);
            cU = s9_ref(gy, gx, drefx, drefy, bx0, by0 - 1);
            cD = s9_ref(gy, gx, drefx, drefy, bx0, by0 + 1);
        }
        float dx_d = cL - 2.0 * c0 + cR, dy_d = cU - 2.0 * c0 + cD;
        sx = dx_d > 1e-5 ? clamp(0.5 * (cL - cR) / max(dx_d, 1e-6), -0.5, 0.5) : 0.0;
        sy = dy_d > 1e-5 ? clamp(0.5 * (cU - cD) / max(dy_d, 1e-6), -0.5, 0.5) : 0.0;
        best_dx = cx0 + box;
        best_dy = cy0 + boy;
    }
    else
    {
        float box = 0.0, boy = 0.0;
        if (is_l0)
        {
            [loop] for (int oy = -1; oy <= 1; ++oy)
            {
                [loop] for (int ox = -1; ox <= 1; ++ox)
                {
                    float s = s_tex_s25(gx, gy, pos.x, pos.y, icx0, icy0, ox, oy, limA.x, limA.y);
                    float dx = cx0 + (float)ox, dy = cy0 + (float)oy;
                    float cost = s + prior_w * (abs(dx - cx) + abs(dy - cy));
                    if (cost < best_cost) { best_cost = cost; box = (float)ox; boy = (float)oy; }
                }
            }
        }
        else
        {
            [loop] for (int oy = -2; oy <= 2; ++oy)
            {
                int xl = 2 - abs(oy);
                [loop] for (int ox = -xl; ox <= xl; ++ox)
                {
                    float s = s_tex_s9(gx, gy, pos.x, pos.y, icx0, icy0, ox, oy, limA.x, limA.y);
                    float dx = cx0 + (float)ox, dy = cy0 + (float)oy;
                    float cost = s + prior_w * (abs(dx - cx) + abs(dy - cy));
                    if (cost < best_cost) { best_cost = cost; box = (float)ox; boy = (float)oy; }
                }
            }
        }
        int bx0 = (int)box, by0 = (int)boy;
        float c0, cL, cR, cU, cD;
        if (is_l0)
        {
            c0 = s_tex_s25(gx, gy, pos.x, pos.y, icx0, icy0, bx0, by0, limA.x, limA.y);
            cL = s_tex_s25(gx, gy, pos.x, pos.y, icx0, icy0, bx0 - 1, by0, limA.x, limA.y);
            cR = s_tex_s25(gx, gy, pos.x, pos.y, icx0, icy0, bx0 + 1, by0, limA.x, limA.y);
            cU = s_tex_s25(gx, gy, pos.x, pos.y, icx0, icy0, bx0, by0 - 1, limA.x, limA.y);
            cD = s_tex_s25(gx, gy, pos.x, pos.y, icx0, icy0, bx0, by0 + 1, limA.x, limA.y);
        }
        else
        {
            c0 = s_tex_s9(gx, gy, pos.x, pos.y, icx0, icy0, bx0, by0, limA.x, limA.y);
            cL = s_tex_s9(gx, gy, pos.x, pos.y, icx0, icy0, bx0 - 1, by0, limA.x, limA.y);
            cR = s_tex_s9(gx, gy, pos.x, pos.y, icx0, icy0, bx0 + 1, by0, limA.x, limA.y);
            cU = s_tex_s9(gx, gy, pos.x, pos.y, icx0, icy0, bx0, by0 - 1, limA.x, limA.y);
            cD = s_tex_s9(gx, gy, pos.x, pos.y, icx0, icy0, bx0, by0 + 1, limA.x, limA.y);
        }
        float dx_d = cL - 2.0 * c0 + cR, dy_d = cU - 2.0 * c0 + cD;
        sx = dx_d > 1e-5 ? clamp(0.5 * (cL - cR) / max(dx_d, 1e-6), -0.5, 0.5) : 0.0;
        sy = dy_d > 1e-5 ? clamp(0.5 * (cU - cD) / max(dy_d, 1e-6), -0.5, 0.5) : 0.0;
        best_dx = cx0 + box;
        best_dy = cy0 + boy;
    }
    outMV[(uint2)pos] = float2(best_dx + sx, best_dy + sy);
}

// ============================================================================
// DIS 光流（Dense Inverse Search）GPU 实现（1:1 对齐 OpenCV modules/video/src/dis_flow.cpp
// 及 variational_refinement.cpp 的核心数学模型，面向 D3D11 Compute 并行化）：
//  - patch_size = 8, patch_stride = 3，金字塔层 l = 5(32x) .. finest_l(默认 2，4x)；
//  - 稀疏搜索：多方向跳跃候选传播 + 均值归一化 SSD 的牛顿梯度下降（invH 预计算，
//    SSD 不降即 break，||cur - S_start|| <= psz 防跑飞回退）；
//  - 致密化：覆盖当前像素的稀疏 patch 按亮度残差 1/max(1,|diff|) 加权平均（凸组合）；
//  - 变分精修：TV-L1 + 梯度恒常性（alpha=20, delta=5, gamma=10, zeta=0.1, eps=0.01, omega=1.6），
//    红黑棋盘 SOR（sorIterations=5）求解增量 dW，每定点迭代 W = W_init + dW 更新线性化点；
//  - 层间先验：U_{l-1} = resize(W_l_init + dW_l) * 2，最细层输出乘 (1 << finest_l) 到 dense。
// 槽位约定：SRV t12..t17（各 kernel 内部独立命名）、UAV u1(f), u6(f), u5(f2), u3(f4), u4(f4), u8(f4)。
// ============================================================================
#define DIS_PSZ 8
#define DIS_PSTR 3
#define DIS_EPS 0.001

RWTexture2D<float>  dOutF    : register(u1);
RWTexture2D<float>  dOutFb   : register(u6);
RWTexture2D<float2> dOutF2   : register(u5);
RWTexture2D<float4> dOutF4   : register(u3);
RWTexture2D<float4> dOutF4_b : register(u4);
RWTexture2D<float4> dOutF4_c : register(u2);

// 1) 亮度金字塔面积均值下采样（等价 resize(INTER_AREA)，对齐 uint8 量化精度）
Texture2D<float> dDownSrc : register(t12);
[numthreads(8, 8, 1)]
void cs_dis_down(uint3 id : SV_DispatchThreadID)
{
    uint dw, dh, sw, sh;
    dOutF.GetDimensions(dw, dh);
    dDownSrc.GetDimensions(sw, sh);
    if (id.x >= dw || id.y >= dh) return;
    float fx0 = (float)id.x * (float)sw / (float)dw;
    float fx1 = (float)(id.x + 1) * (float)sw / (float)dw;
    float fy0 = (float)id.y * (float)sh / (float)dh;
    float fy1 = (float)(id.y + 1) * (float)sh / (float)dh;
    int x0 = (int)floor(fx0), x1 = (int)ceil(fx1) - 1;
    int y0 = (int)floor(fy0), y1 = (int)ceil(fy1) - 1;
    float acc = 0.0, wsum = 0.0;
    [loop] for (int y = y0; y <= y1; ++y)
    {
        float wy = min(fy1, (float)(y + 1)) - max(fy0, (float)y);
        int yy = clamp(y, 0, (int)sh - 1);
        [loop] for (int x = x0; x <= x1; ++x)
        {
            float wx = min(fx1, (float)(x + 1)) - max(fx0, (float)x);
            int xx = clamp(x, 0, (int)sw - 1);
            float w = wx * wy;
            acc += w * dDownSrc.Load(int3(xx, yy, 0));
            wsum += w;
        }
    }
    float v = acc / max(wsum, 1e-6);
    // OpenCV I0s 为 CV_8U：量化到 1/255 网格，保留 R16_FLOAT 存储
    dOutF[id.xy] = floor(v * 255.0 + 0.5) / 255.0;
}

// 2) 空间梯度 spatialGradient（3x3 Sobel 无 scale，亮度 0..255 域，BORDER_REPLICATE）
Texture2D<float> dGradSrc : register(t12);
[numthreads(8, 8, 1)]
void cs_dis_grad(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    dOutF2.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    int x = (int)id.x, y = (int)id.y;
    int2 lim = int2((int)w - 1, (int)h - 1);
    #define DG_XX(xx, yy) (dGradSrc.Load(int3(clamp(xx, 0, lim.x), clamp(yy, 0, lim.y), 0)) * 255.0)
    float tl = DG_XX(x - 1, y - 1), tc = DG_XX(x, y - 1), tr = DG_XX(x + 1, y - 1);
    float ml = DG_XX(x - 1, y),     mr = DG_XX(x + 1, y);
    float bl = DG_XX(x - 1, y + 1), bc = DG_XX(x, y + 1), br = DG_XX(x + 1, y + 1);
    #undef DG_XX
    float gx = (tr + 2.0 * mr + br) - (tl + 2.0 * ml + bl);
    float gy = (bl + 2.0 * bc + br) - (tl + 2.0 * tc + tr);
    dOutF2[id.xy] = float2(gx, gy);
}

// 3) 结构张量（8x8 patch 积分）-> 逆矩阵 (invH11, invH12, invH22) 与梯度均值 (xs, ys)
Texture2D<float2> dTenGrad : register(t15);
[numthreads(8, 8, 1)]
void cs_dis_tensor(uint3 id : SV_DispatchThreadID)
{
    uint ws, hs;
    dOutF4.GetDimensions(ws, hs);
    if (id.x >= ws || id.y >= hs) return;
    int j0 = (int)id.x * DIS_PSTR, i0 = (int)id.y * DIS_PSTR;
    float xx = 0.0, yy = 0.0, xy = 0.0, xs = 0.0, ys = 0.0;
    [unroll] for (int ky = 0; ky < DIS_PSZ; ++ky)
    {
        [unroll] for (int kx = 0; kx < DIS_PSZ; ++kx)
        {
            float2 g = dTenGrad.Load(int3(j0 + kx, i0 + ky, 0));
            xx += g.x * g.x;
            yy += g.y * g.y;
            xy += g.x * g.y;
            xs += g.x;
            ys += g.y;
        }
    }
    float detH = xx * yy - xy * xy;
    if (abs(detH) < DIS_EPS) detH = DIS_EPS;
    dOutF4[id.xy] = float4(yy / detH, -xy / detH, xx / detH, 0.0);
    dOutF4_b[id.xy] = float4(xs, ys, 0.0, 0.0);
}

// 4) 稀疏场初值：patch 中心像素处的上一层稠密先验流（OpenCV 877~878 行）
Texture2D<float2> dInitPrior : register(t12);
[numthreads(8, 8, 1)]
void cs_dis_init_s(uint3 id : SV_DispatchThreadID)
{
    uint ws, hs, lw, lh;
    dOutF2.GetDimensions(ws, hs);
    dInitPrior.GetDimensions(lw, lh);
    if (id.x >= ws || id.y >= hs) return;
    int cx = min((int)id.x * DIS_PSTR + DIS_PSZ / 2, (int)lw - 1);
    int cy = min((int)id.y * DIS_PSTR + DIS_PSZ / 2, (int)lh - 1);
    dOutF2[id.xy] = dInitPrior.Load(int3(cx, cy, 0));
}

// 5) 稀疏搜索：候选传播（self + 2 方向邻）+ 均值归一化 SSD 牛顿下降
Texture2D<float2> dSpIn    : register(t12);
Texture2D<float>  dLumA    : register(t13);
Texture2D<float>  dLumB    : register(t14);
Texture2D<float2> dPropGr  : register(t15);
Texture2D<float4> dInvH    : register(t16);
Texture2D<float4> dGMean   : register(t17);

float dis_bilin_b(float2 bp, float2 dim)
{
    // OpenCV INIT_BILINEAR_WEIGHTS 允许图外 [-psz+1, w-1]（border=16 replicate）；
    // 在 [-psz+1, -0.5] 区间 replicate 后双线性恒等于边缘像素，硬件 CLAMP 采样同样返回边缘像素。
    float2 uv = (bp + 0.5) / dim;
    return dLumB.SampleLevel(samp, uv, 0).r * 255.0;
}

float dis_patch_ssd(int2 i0, float2 u, float2 dim)
{
    float sd = 0.0, sd2 = 0.0;
    [unroll] for (int ky = 0; ky < DIS_PSZ; ++ky)
    {
        [unroll] for (int kx = 0; kx < DIS_PSZ; ++kx)
        {
            float a = dLumA.Load(int3(i0.x + kx, i0.y + ky, 0)) * 255.0;
            float b = dis_bilin_b(float2((float)(i0.x + kx), (float)(i0.y + ky)) + u, dim);
            float df = b - a;
            sd += df;
            sd2 += df * df;
        }
    }
    return sd2 - sd * sd * (1.0 / 64.0);
}

void dis_patch_full(int2 i0, float2 u, float2 dim, float2 gm, out float ssd, out float dux, out float duy)
{
    float sd = 0.0, sd2 = 0.0, sdx = 0.0, sdy = 0.0;
    [unroll] for (int ky = 0; ky < DIS_PSZ; ++ky)
    {
        [unroll] for (int kx = 0; kx < DIS_PSZ; ++kx)
        {
            float a = dLumA.Load(int3(i0.x + kx, i0.y + ky, 0)) * 255.0;
            float b = dis_bilin_b(float2((float)(i0.x + kx), (float)(i0.y + ky)) + u, dim);
            float2 g = dPropGr.Load(int3(i0.x + kx, i0.y + ky, 0));
            float df = b - a;
            sd += df;
            sd2 += df * df;
            sdx += df * g.x;
            sdy += df * g.y;
        }
    }
    ssd = sd2 - sd * sd * (1.0 / 64.0);
    dux = sdx - sd * gm.x * (1.0 / 64.0);
    duy = sdy - sd * gm.y * (1.0 / 64.0);
}

[numthreads(8, 8, 1)]
void cs_dis_prop(uint3 id : SV_DispatchThreadID)
{
    uint ws, hs, lw, lh;
    dOutF2.GetDimensions(ws, hs);
    dLumA.GetDimensions(lw, lh);
    if (id.x >= ws || id.y >= hs) return;
    int step = max(1, (int)p0.z);
    int n_inner = max(1, (int)p0.w);
    int dir_x = (int)p1.x;
    int dir_y = (int)p1.y;
    float2 dim = float2((float)lw, (float)lh);
    int2 i0 = int2((int)id.x * DIS_PSTR, (int)id.y * DIS_PSTR);

    // 候选 0：自身上一轮流
    float2 best_u = dSpIn.Load(int3((int)id.x, (int)id.y, 0));
    float min_ssd = dis_patch_ssd(i0, best_u, dim);

    // 候选 1：方向邻 1（沿水平扫描方向邻居）
    int n1x = (int)id.x - dir_x * step;
    if (n1x >= 0 && n1x < (int)ws)
    {
        float2 cu = dSpIn.Load(int3(n1x, (int)id.y, 0));
        float cs = dis_patch_ssd(i0, cu, dim);
        if (cs < min_ssd) { min_ssd = cs; best_u = cu; }
    }
    // 候选 2：方向邻 2（垂直方向邻居）
    int n2y = (int)id.y - dir_y * step;
    if (n2y >= 0 && n2y < (int)hs)
    {
        float2 cu = dSpIn.Load(int3((int)id.x, n2y, 0));
        float cs = dis_patch_ssd(i0, cu, dim);
        if (cs < min_ssd) { min_ssd = cs; best_u = cu; }
    }

    float4 ih = dInvH.Load(int3((int)id.x, (int)id.y, 0));
    float2 gm = dGMean.Load(int3((int)id.x, (int)id.y, 0)).xy;
    float invH11 = ih.x, invH12 = ih.y, invH22 = ih.z;

    float2 s_start = best_u;
    float2 cur = best_u;
    float prev_ssd = 1e20;
    [loop] for (int t = 0; t < n_inner; ++t)
    {
        float ssd, dux, duy;
        dis_patch_full(i0, cur, dim, gm, ssd, dux, duy);
        float dx = invH11 * dux + invH12 * duy;
        float dy = invH12 * dux + invH22 * duy;
        cur.x -= dx;
        cur.y -= dy;
        if (ssd >= prev_ssd) break;
        prev_ssd = ssd;
    }
    float2 dS = cur - s_start;
    if (dot(dS, dS) <= (float)(DIS_PSZ * DIS_PSZ))
    {
        best_u = cur;
    }
    dOutF2[id.xy] = best_u;
}

// 6) 致密化：覆盖当前稠密像素的稀疏 patch 按残差权重凸组合（OpenCV 1030~1082 行）
Texture2D<float2> dDensSp  : register(t12);
Texture2D<float>  dDensLA  : register(t13);
Texture2D<float>  dDensLB  : register(t14);
[numthreads(8, 8, 1)]
void cs_dis_dens(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    dOutF2.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    int x = (int)id.x, y = (int)id.y;
    int end_is = min(y / DIS_PSTR, ((int)h - DIS_PSZ) / DIS_PSTR);
    int start_is = min(max(0, y - DIS_PSZ + DIS_PSTR) / DIS_PSTR, end_is);
    int end_js = min(x / DIS_PSTR, ((int)w - DIS_PSZ) / DIS_PSTR);
    int start_js = min(max(0, x - DIS_PSZ + DIS_PSTR) / DIS_PSTR, end_js);

    float a0 = dDensLA.Load(int3(x, y, 0)) * 255.0;
    float2 sum_u = float2(0.0, 0.0);
    float sum_c = 0.0;
    float2 limf = float2((float)w - 1.001, (float)h - 1.001);
    [loop] for (int is = start_is; is <= end_is; ++is)
    {
        [loop] for (int js = start_js; js <= end_js; ++js)
        {
            float2 s = dDensSp.Load(int3(js, is, 0));
            float2 pm = clamp(float2((float)x, (float)y) + s, float2(0.0, 0.0), limf);
            int2 pl = int2((int)pm.x, (int)pm.y);
            float2 f = pm - (float2)pl;
            float b00 = dDensLB.Load(int3(pl.x, pl.y, 0)) * 255.0;
            float b10 = dDensLB.Load(int3(pl.x + 1, pl.y, 0)) * 255.0;
            float b01 = dDensLB.Load(int3(pl.x, pl.y + 1, 0)) * 255.0;
            float b11 = dDensLB.Load(int3(pl.x + 1, pl.y + 1, 0)) * 255.0;
            float bv = (1.0 - f.x) * (1.0 - f.y) * b00 + f.x * (1.0 - f.y) * b10
                     + (1.0 - f.x) * f.y * b01 + f.x * f.y * b11;
            float diff = bv - a0;
            float coef = 1.0 / max(1.0, abs(diff));
            sum_u += coef * s;
            sum_c += coef;
        }
    }
    dOutF2[id.xy] = sum_u / max(sum_c, 1e-8);
}

// 7) 变分预处理：W_init 在 dis_w（t12），亮度 A（t13）、亮度 B（t14），计算 averagedI、Iz 并清零 dW
Texture2D<float2> dVrW0 : register(t12);
Texture2D<float>  dVrLA : register(t13);
Texture2D<float>  dVrLB : register(t14);
[numthreads(8, 8, 1)]
void cs_dis_vr_prep(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    dOutF.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    float2 W = dVrW0.Load(int3((int)id.x, (int)id.y, 0));
    float a = dVrLA.Load(int3((int)id.x, (int)id.y, 0)) * 255.0;
    float2 uv = (float2((float)id.x, (float)id.y) + W + 0.5) / float2((float)w, (float)h);
    float b = dVrLB.SampleLevel(samp, uv, 0).r * 255.0;
    dOutF[id.xy] = 0.5 * (a + b);   // averagedI
    dOutFb[id.xy] = b - a;          // Iz = warpedI - I0（subtractOp(warpedI, I0)）
    dOutF2[id.xy] = float2(0.0, 0.0);
}

// 8) 变分导数：ksize=1 Sobel（[-1,0,1] 无 scale）一阶与二阶导，BORDER_REPLICATE
Texture2D<float> dDerAvg : register(t12);
Texture2D<float> dDerIz  : register(t13);
float d_load_avg(int x, int y, int2 lim) { return dDerAvg.Load(int3(clamp(x, 0, lim.x), clamp(y, 0, lim.y), 0)); }
float d_load_iz(int x, int y, int2 lim)  { return dDerIz.Load(int3(clamp(x, 0, lim.x), clamp(y, 0, lim.y), 0)); }
[numthreads(8, 8, 1)]
void cs_dis_vr_derivs(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    dOutF4.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    int x = (int)id.x, y = (int)id.y;
    int2 lim = int2((int)w - 1, (int)h - 1);
    // Ix(x,y) = avg(x+1,y) - avg(x-1,y)
    float Ix = d_load_avg(x + 1, y, lim) - d_load_avg(x - 1, y, lim);
    float Iy = d_load_avg(x, y + 1, lim) - d_load_avg(x, y - 1, lim);
    float Iz = d_load_iz(x, y, lim);
    // Ixz, Iyz 是对 Iz 求 ksize=1 Sobel
    float Ixz = d_load_iz(x + 1, y, lim) - d_load_iz(x - 1, y, lim);
    float Iyz = d_load_iz(x, y + 1, lim) - d_load_iz(x, y - 1, lim);
    // 二阶导：对 Ix 求 x 导得 Ixx = Ix(x+1) - Ix(x-1) = avg(x+2) - 2*avg(x) + avg(x-2)
    float a0 = d_load_avg(x, y, lim);
    float Ixx = d_load_avg(x + 2, y, lim) - 2.0 * a0 + d_load_avg(x - 2, y, lim);
    float Iyy = d_load_avg(x, y + 2, lim) - 2.0 * a0 + d_load_avg(x, y - 2, lim);
    // Ixy = (Ix)(y) 求导 = [avg(x+1,y+1)-avg(x-1,y+1)] - [avg(x+1,y-1)-avg(x-1,y-1)]
    float Ixy = (d_load_avg(x + 1, y + 1, lim) - d_load_avg(x - 1, y + 1, lim))
              - (d_load_avg(x + 1, y - 1, lim) - d_load_avg(x - 1, y - 1, lim));
    dOutF4[id.xy]   = float4(Ix, Iy, Iz, 0.0);
    dOutF4_b[id.xy] = float4(Ixx, Ixy, Iyy, 0.0);
    dOutF4_c[id.xy] = float4(Ixz, Iyz, 0.0, 0.0);
}

// 9) 变分系数：DataTerm + Smoothness（合并为普通 (x,y) 对称 Neumann 闭合，内部与红黑式严格等价）
Texture2D<float4> dCoD0 : register(t12);
Texture2D<float4> dCoD1 : register(t13);
Texture2D<float4> dCoD2 : register(t14);
Texture2D<float2> dCoDW : register(t15);
Texture2D<float2> dCoW0 : register(t16);

// 边权重 wedge(x,y)：代表从 (x,y) 向右的平滑权重，梯度取当前迭代流 tempW = W_init + dW（对齐 HorPass cW_u）
float d_vr_wedge(int x, int y, int2 lim)
{
    int xc = clamp(x, 0, lim.x), yc = clamp(y, 0, lim.y);
    int xr = min(xc + 1, lim.x), yd = min(yc + 1, lim.y);
    float2 wc = dCoW0.Load(int3(xc, yc, 0)) + dCoDW.Load(int3(xc, yc, 0));
    float2 wr = dCoW0.Load(int3(xr, yc, 0)) + dCoDW.Load(int3(xr, yc, 0));
    float2 wd = dCoW0.Load(int3(xc, yd, 0)) + dCoDW.Load(int3(xc, yd, 0));
    float2 ux = wr - wc;
    float2 uy = wd - wc;
    float eps2 = 0.01 * 0.01; // DIS epsilon = 0.01
    return 10.0 / sqrt(dot(ux, ux) + dot(uy, uy) + eps2); // alpha/2 = 20/2 = 10
}

[numthreads(8, 8, 1)]
void cs_dis_vr_coeff(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    dOutF4.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    int x = (int)id.x, y = (int)id.y;
    int2 lim = int2((int)w - 1, (int)h - 1);

    float4 d0 = dCoD0.Load(int3(x, y, 0)); // Ix, Iy, Iz
    float4 d1 = dCoD1.Load(int3(x, y, 0)); // Ixx, Ixy, Iyy
    float2 d2 = dCoD2.Load(int3(x, y, 0)).xy; // Ixz, Iyz
    float2 dW = dCoDW.Load(int3(x, y, 0));

    const float zeta2 = 0.01;          // (0.1)^2
    const float eps2 = 0.0001;         // (0.01)^2
    const float delta2 = 2.5;          // delta/2 = 5/2
    const float gamma2 = 5.0;          // gamma/2 = 10/2

    // Step 1: color constancy
    float derivNorm = d0.x * d0.x + d0.y * d0.y + zeta2;
    float Ik1z = d0.z + d0.x * dW.x + d0.y * dW.y;
    float weight = (delta2 / sqrt(Ik1z * Ik1z / derivNorm + eps2)) / derivNorm;
    float A11 = weight * d0.x * d0.x + zeta2;
    float A12 = weight * d0.x * d0.y;
    float A22 = weight * d0.y * d0.y + zeta2;
    float b1 = -weight * d0.z * d0.x;
    float b2 = -weight * d0.z * d0.y;

    // Step 2: gradient constancy
    float derivNormX = d1.x * d1.x + d1.y * d1.y + zeta2;
    float derivNormY = d1.z * d1.z + d1.y * d1.y + zeta2;
    float Ik1zx = d2.x + d1.x * dW.x + d1.y * dW.y;
    float Ik1zy = d2.y + d1.y * dW.x + d1.z * dW.y;
    float gw = gamma2 / sqrt(Ik1zx * Ik1zx / derivNormX + Ik1zy * Ik1zy / derivNormY + eps2);
    A11 += gw * (d1.x * d1.x / derivNormX + d1.y * d1.y / derivNormY);
    A12 += gw * (d1.x * d1.y / derivNormX + d1.y * d1.z / derivNormY);
    A22 += gw * (d1.y * d1.y / derivNormX + d1.z * d1.z / derivNormY);
    b1  += -gw * (d1.x * d2.x / derivNormX + d1.y * d2.y / derivNormY);
    b2  += -gw * (d1.y * d2.x / derivNormX + d1.z * d2.y / derivNormY);

    // 平滑项（四邻域边权重：右/下用 wC，左用 wL，上用 wU，与 OpenCV SOR 一致）
    float wC = d_vr_wedge(x, y, lim);
    float wL = d_vr_wedge(x - 1, y, lim);
    float wU = d_vr_wedge(x, y - 1, lim);

    float2 Wc = dCoW0.Load(int3(x, y, 0));
    float2 Wr = dCoW0.Load(int3(min(x + 1, lim.x), y, 0));
    float2 Wl = dCoW0.Load(int3(max(x - 1, 0), y, 0));
    float2 Wd = dCoW0.Load(int3(x, min(y + 1, lim.y), 0));
    float2 Wu = dCoW0.Load(int3(x, max(y - 1, 0), 0));

    A11 += wL + 2.0 * wC + wU;
    A22 += wL + 2.0 * wC + wU;
    b1  += wL * (Wl.x - Wc.x) + wC * (Wr.x - Wc.x) + wU * (Wu.x - Wc.x) + wC * (Wd.x - Wc.x);
    b2  += wL * (Wl.y - Wc.y) + wC * (Wr.y - Wc.y) + wU * (Wu.y - Wc.y) + wC * (Wd.y - Wc.y);

    dOutF4[id.xy]   = float4(A11, A12, A22, b2);
    dOutF[id.xy]    = b1;
    dOutF4_b[id.xy] = float4(wL, wC, wU, 0.0);
}

// 10) 红黑 SOR：p3.x = color（0 = 红 (x+y) 偶，1 = 黑 (x+y) 奇），p3.y = omega（1.6）
Texture2D<float4> dSorA  : register(t12);
Texture2D<float>  dSorB1 : register(t13);
Texture2D<float4> dSorW  : register(t14);
Texture2D<float2> dSorDW : register(t15);
float2 d_load_dw(int x, int y, int2 lim)
{
    return dSorDW.Load(int3(clamp(x, 0, lim.x), clamp(y, 0, lim.y), 0));
}
[numthreads(8, 8, 1)]
void cs_dis_vr_sor(uint3 id : SV_DispatchThreadID)
{
    uint w, h;
    dOutF2.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) return;
    int x = (int)id.x, y = (int)id.y;
    float2 cur_dw = dSorDW.Load(int3(x, y, 0));
    int color = (int)p3.x;
    if (((x + y) & 1) != color)
    {
        dOutF2[id.xy] = cur_dw; // 非当前棋盘色保持原值（写回 ping-pong 缓冲）
        return;
    }
    int2 lim = int2((int)w - 1, (int)h - 1);
    float4 a = dSorA.Load(int3(x, y, 0));
    float b1 = dSorB1.Load(int3(x, y, 0));
    float b2 = a.w;
    float A11 = a.x, A12 = a.y, A22 = a.z;
    float4 ww = dSorW.Load(int3(x, y, 0)); // wL, wC, wU
    float wL = ww.x, wC = ww.y, wU = ww.z;

    float2 dwL = d_load_dw(x - 1, y, lim);
    float2 dwR = d_load_dw(x + 1, y, lim);
    float2 dwU = d_load_dw(x, y - 1, lim);
    float2 dwD = d_load_dw(x, y + 1, lim);

    float sigmaU = wL * dwL.x + wC * dwR.x + wU * dwU.x + wC * dwD.x;
    float sigmaV = wL * dwL.y + wC * dwR.y + wU * dwU.y + wC * dwD.y;
    float omega = p3.y;
    float du = cur_dw.x + omega * ((sigmaU + b1 - cur_dw.y * A12) / A11 - cur_dw.x);
    float dv = cur_dw.y + omega * ((sigmaV + b2 - du * A12) / A22 - cur_dw.y);
    dOutF2[id.xy] = float2(du, dv);
}

// 11) 层间先验上采样：U_{l-1}(x,y) = resize(W_init_l + dW_l)(x,y) * 2
Texture2D<float2> dUpW0 : register(t12);
Texture2D<float2> dUpDW : register(t13);
[numthreads(8, 8, 1)]
void cs_dis_up_next(uint3 id : SV_DispatchThreadID)
{
    uint ow, oh;
    dOutF2.GetDimensions(ow, oh);
    if (id.x >= ow || id.y >= oh) return;
    float2 uv = (float2((float)id.x, (float)id.y) + 0.5) / float2((float)ow, (float)oh);
    float2 w0 = dUpW0.SampleLevel(samp, uv, 0);
    // dW 是 R32G32_FLOAT（不保证硬件线性过滤），手动双线性读 dw：
    uint dw_w, dw_h;
    dUpDW.GetDimensions(dw_w, dw_h);
    float2 px = uv * float2((float)dw_w, (float)dw_h) - 0.5;
    float2 p0f = floor(px);
    float2 fr = px - p0f;
    int2 pi = int2((int)p0f.x, (int)p0f.y);
    int2 dlim = int2((int)dw_w - 1, (int)dw_h - 1);
    float2 d00 = dUpDW.Load(int3(clamp(pi.x, 0, dlim.x), clamp(pi.y, 0, dlim.y), 0));
    float2 d10 = dUpDW.Load(int3(clamp(pi.x + 1, 0, dlim.x), clamp(pi.y, 0, dlim.y), 0));
    float2 d01 = dUpDW.Load(int3(clamp(pi.x, 0, dlim.x), clamp(pi.y + 1, 0, dlim.y), 0));
    float2 d11 = dUpDW.Load(int3(clamp(pi.x + 1, 0, dlim.x), clamp(pi.y + 1, 0, dlim.y), 0));
    float2 dv = lerp(lerp(d00, d10, fr.x), lerp(d01, d11, fr.x), fr.y);
    dOutF2[id.xy] = (w0 + dv) * 2.0;
}

// 12) 最细层输出到 dense[dir]：resize(W_init + dW) * (1 << finest_l)（cb p0.z 传缩放倍数）
Texture2D<float2> dOutW0 : register(t12);
Texture2D<float2> dOutDW : register(t13);
[numthreads(8, 8, 1)]
void cs_dis_out(uint3 id : SV_DispatchThreadID)
{
    uint ow, oh;
    dOutF2.GetDimensions(ow, oh);
    if (id.x >= ow || id.y >= oh) return;
    float2 uv = (float2((float)id.x, (float)id.y) + 0.5) / float2((float)ow, (float)oh);
    float2 w0 = dOutW0.SampleLevel(samp, uv, 0);
    uint dw_w, dw_h;
    dOutDW.GetDimensions(dw_w, dw_h);
    float2 px = uv * float2((float)dw_w, (float)dw_h) - 0.5;
    float2 p0f = floor(px);
    float2 fr = px - p0f;
    int2 pi = int2((int)p0f.x, (int)p0f.y);
    int2 dlim = int2((int)dw_w - 1, (int)dw_h - 1);
    float2 d00 = dOutDW.Load(int3(clamp(pi.x, 0, dlim.x), clamp(pi.y, 0, dlim.y), 0));
    float2 d10 = dOutDW.Load(int3(clamp(pi.x + 1, 0, dlim.x), clamp(pi.y, 0, dlim.y), 0));
    float2 d01 = dOutDW.Load(int3(clamp(pi.x, 0, dlim.x), clamp(pi.y + 1, 0, dlim.y), 0));
    float2 d11 = dOutDW.Load(int3(clamp(pi.x + 1, 0, dlim.x), clamp(pi.y + 1, 0, dlim.y), 0));
    float2 dv = lerp(lerp(d00, d10, fr.x), lerp(d01, d11, fr.x), fr.y);
    dOutF2[id.xy] = (w0 + dv) * p0.z;
}

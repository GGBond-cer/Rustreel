//! rust-dy 内置实时插帧：D3D11 Compute 光流插帧管线（自研实现）。
//!
//! 设计要点（对应帧间运动分析结论，见项目内部分析文档）：
//! * **只插视频舞台区**：输入是解码后的 NV12 纹理，输出是 RGBA 中间帧纹理；
//!   D2D 界面在插帧结果之上合成，UI/弹幕/按钮永不被插帧扭曲。
//! * **每对真实帧只算一次光流**，每个合成帧只跑一次 warp+blend。
//! * **不做缩放**：全分辨率 RGBA 输出，分辨率与源帧完全一致。
//! * **遮挡/切镜安全**：前后一致性检验 + 中值去离群 + 置信度回退到线性混合。
//! * **关闭时零开销**：不分配任何纹理/着色器。

use std::ffi::c_void;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const CS_NV12_RGB: &[u8] = include_bytes!("../shaders/nv12_rgb.cso");
const CS_Y_DOWN: &[u8] = include_bytes!("../shaders/y_down.cso");
const CS_FLOW_PREDICT: &[u8] = include_bytes!("../shaders/flow_predict.cso");
const CS_PYR_DOWN: &[u8] = include_bytes!("../shaders/pyr_down.cso");
const CS_BM_COARSE: &[u8] = include_bytes!("../shaders/bm_coarse.cso");
const CS_BM_REFINE: &[u8] = include_bytes!("../shaders/bm_refine.cso");
// v1.0.68 方案A：refine 编译期特化（常量半径全展开）。R=2 供 q0/q1，R=3 供 q2。
const CS_FLOW_SMOOTH: &[u8] = include_bytes!("../shaders/flow_smooth.cso");
// v1.1.2：画质档光流场 5x5 可分离盒式平滑（水平/垂直两趟，去掉像素级抖动）
const CS_FLOW_BLUR: &[u8] = include_bytes!("../shaders/flow_blur.cso");
const CS_OCCL_MASK: &[u8] = include_bytes!("../shaders/occl_mask.cso");
const CS_OCCL_BLUR: &[u8] = include_bytes!("../shaders/occl_blur.cso");
const CS_BLEND: &[u8] = include_bytes!("../shaders/blend.cso");
const CS_BLEND_Q: &[u8] = include_bytes!("../shaders/blend_q.cso");
const CS_CUT: &[u8] = include_bytes!("../shaders/cut.cso");
const CS_DIFF: &[u8] = include_bytes!("../shaders/diff.cso");
const CS_JITTER: &[u8] = include_bytes!("../shaders/jitter.cso");
const CS_JITTER_FLOW: &[u8] = include_bytes!("../shaders/jitter_flow.cso");

// DIS（Dense Inverse Search）GPU 光流内核
const CS_DIS_DOWN: &[u8] = include_bytes!("../shaders/dis_down.cso");
const CS_DIS_GRAD: &[u8] = include_bytes!("../shaders/dis_grad.cso");
const CS_DIS_TENSOR: &[u8] = include_bytes!("../shaders/dis_tensor.cso");
const CS_DIS_INIT_S: &[u8] = include_bytes!("../shaders/dis_init_s.cso");
const CS_DIS_PROP: &[u8] = include_bytes!("../shaders/dis_prop.cso");
const CS_DIS_DENS: &[u8] = include_bytes!("../shaders/dis_dens.cso");
const CS_DIS_VR_PREP: &[u8] = include_bytes!("../shaders/dis_vr_prep.cso");
const CS_DIS_VR_DERIVS: &[u8] = include_bytes!("../shaders/dis_vr_derivs.cso");
const CS_DIS_VR_COEFF: &[u8] = include_bytes!("../shaders/dis_vr_coeff.cso");
const CS_DIS_VR_SOR: &[u8] = include_bytes!("../shaders/dis_vr_sor.cso");
const CS_DIS_UP_NEXT: &[u8] = include_bytes!("../shaders/dis_up_next.cso");
const CS_DIS_OUT: &[u8] = include_bytes!("../shaders/dis_out.cso");

/// 1 秒窗口的插帧画面抖动指标（口径见 2026-12-19 指标规格）。
#[derive(Clone, Copy, Debug, Default)]
pub struct JitterSample {
    /// 静止区位移误差 E_static（0–255 亮度域）
    pub e_static: f32,
    /// 静止区 |S-A|>16 像素占比（%）
    pub static_bad_pct: f32,
    /// 字幕/水印区（底部 15% + 四角）E_static
    pub subtitle_e: f32,
    /// 运动区重影率：非静止区 S 与 A/B 都差 >32 的像素占比（%）
    pub ghost_pct: f32,
    /// 光流场平滑度：相邻像素向量差均值（全分辨率像素）
    pub flow_smooth: f32,
    /// 光流突变点占比（%）
    pub flow_sudden_pct: f32,
    /// 往返一致性误差均值（全分辨率像素）
    pub fb_err: f32,
    /// 往返一致性误差 >2px 的像素占比（%）
    pub fb_bad_pct: f32,
    /// 本窗口累计统计的合成帧数
    pub frames: u32,
}

/// v1.1.1：cs_cut 一次扫描同时给出的「切镜分数 + 光流可靠性分子/分母」。
#[derive(Clone, Copy, Debug, Default)]
pub struct CutStat {
    /// 全图平均 min(原始帧差, 运动补偿残差)（0..255 亮度域）—— 切镜判据（旧口径）
    pub score: f32,
    /// 全图平均原始帧差 |A-B|（0..255 亮度域）—— 光流可靠性分母
    pub raw_avg: f32,
    /// 全图平均前向 warp 残差 |A(x) - B(x+mv)|（0..255 亮度域）—— 光流可靠性分子
    pub comp_avg: f32,
}

impl CutStat {
    /// 光流解释率 = comp_avg / raw_avg：越小说明 warp 解释掉的帧差越多（光流越可信）。
    /// 快速运动追不上时残余≈原始帧差 → 比值趋于 1。raw_avg 近似为 0（静止帧）返回 0。
    pub fn flow_ratio(&self) -> f32 {
        if self.raw_avg > 1e-3 {
            self.comp_avg / self.raw_avg
        } else {
            0.0
        }
    }

    /// 光流是否已经不可信：原始帧差大（确实在动）且 warp 后残差几乎没减少。
    /// 判定本体是 interp_policy::flow_unreliable（纯函数，单测在 interp_policy）。
    pub fn flow_unreliable(&self, min_raw: f32, min_ratio: f32) -> bool {
        crate::interp_policy::flow_unreliable(self.raw_avg, self.comp_avg, min_raw, min_ratio)
    }
}

/// 一张「SRV + UAV 双绑定」的中间纹理。
pub struct GpuTex {
    pub tex: ID3D11Texture2D,
    pub srv: ID3D11ShaderResourceView,
    pub uav: ID3D11UnorderedAccessView,
    pub w: u32,
    pub h: u32,
}

impl GpuTex {
    unsafe fn new(
        device: &ID3D11Device,
        w: u32,
        h: u32,
        format: DXGI_FORMAT,
    ) -> Result<GpuTex, String> {
        let w = w.max(1);
        let h = h.max(1);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .map_err(|e| format!("interp CreateTexture2D({}x{}): {}", w, h, e))?;
        let tex = tex.ok_or("interp CreateTexture2D null")?;

        let sdesc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION(4),
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
            },
        };
        let res: ID3D11Resource = tex.cast().map_err(|e| format!("interp cast res: {}", e))?;
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        device
            .CreateShaderResourceView(&res, Some(&sdesc), Some(&mut srv))
            .map_err(|e| format!("interp CreateSRV: {}", e))?;
        let srv = srv.ok_or("interp SRV null")?;

        let udesc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
            },
        };
        let mut uav: Option<ID3D11UnorderedAccessView> = None;
        device
            .CreateUnorderedAccessView(&res, Some(&udesc), Some(&mut uav))
            .map_err(|e| format!("interp CreateUAV: {}", e))?;
        let uav = uav.ok_or("interp UAV null")?;

        Ok(GpuTex { tex, srv, uav, w, h })
    }
}

/// 单层 DIS 变分精修（TV-L1 + 梯度恒常性红黑 SOR）临时纹理集。
struct DisVrTex {
    avg: GpuTex,   // R32_FLOAT averagedI
    iz: GpuTex,    // R32_FLOAT Iz
    d0: GpuTex,    // float4: Ix, Iy, Iz, 0
    d1: GpuTex,    // float4: Ixx, Ixy, Iyy, 0
    d2: GpuTex,    // float4: Ixz, Iyz, 0, 0
    a: GpuTex,     // float4: A11, A12, A22, b2
    b1: GpuTex,    // R32_FLOAT b1
    w: GpuTex,     // float4: wL, wC, wU, 0
    dw: [GpuTex; 2], // R16G16_FLOAT dW ping-pong
}

impl DisVrTex {
    unsafe fn new(device: &ID3D11Device, w: u32, h: u32) -> Result<Self, String> {
        const F4: DXGI_FORMAT = DXGI_FORMAT_R32G32B32A32_FLOAT;
        Ok(DisVrTex {
            avg: GpuTex::new(device, w, h, DXGI_FORMAT_R32_FLOAT)?,
            iz: GpuTex::new(device, w, h, DXGI_FORMAT_R32_FLOAT)?,
            d0: GpuTex::new(device, w, h, F4)?,
            d1: GpuTex::new(device, w, h, F4)?,
            d2: GpuTex::new(device, w, h, F4)?,
            a: GpuTex::new(device, w, h, F4)?,
            b1: GpuTex::new(device, w, h, DXGI_FORMAT_R32_FLOAT)?,
            w: GpuTex::new(device, w, h, F4)?,
            dw: [GpuTex::new(device, w, h, FLOW_FMT)?, GpuTex::new(device, w, h, FLOW_FMT)?],
        })
    }
}

/// 插帧管线。`new` 之后按 `feed_a` / `feed_b` / `generate` 顺序驱动。
pub struct Interp {
    cs_nv12: ID3D11ComputeShader,
    cs_down: ID3D11ComputeShader,
    cs_predict: ID3D11ComputeShader,
    cs_pyr_down: ID3D11ComputeShader,
    cs_bm_coarse: ID3D11ComputeShader,
    cs_bm_refine: ID3D11ComputeShader,
    cs_smooth: ID3D11ComputeShader,
    cs_flow_blur: ID3D11ComputeShader,
    cs_occl_mask: ID3D11ComputeShader,
    cs_occl_blur: ID3D11ComputeShader,
    cs_blend: ID3D11ComputeShader,
    cs_blend_q: ID3D11ComputeShader,
    cs_cut: ID3D11ComputeShader,
    cs_diff: ID3D11ComputeShader,
    cs_jitter: ID3D11ComputeShader,
    cs_jitter_flow: ID3D11ComputeShader,
    /// 2x1 R32_UINT：[0]=sum(|A-B|*1024) [1]=采样点数（切镜检测累加器）
    cut_stat: GpuTex,
    /// 切镜统计 staging（v1.0.66 起常驻复用，不再每对帧 CreateTexture2D）
    cut_staging: ID3D11Texture2D,
    /// 2x1 R32_UINT：预检缩略帧差累加器（sum*1024, count）
    diff_stat: GpuTex,
    diff_staging: ID3D11Texture2D,
    /// 上一对上传时已发起 copy，下一对上传时懒读回（DO_NOT_WAIT，不阻塞）
    diff_pending: bool,
    diff_err: u64,
    /// 最近一次成功读回的当前对缩略平均帧差（0..255 亮度域）；None = 尚无/未就绪
    last_diff: Option<f32>,
    /// 本次 upload(slot=1) 提交的帧差序号与已读回序号（保证只消费当前对结果，绝不滞后 1 对）
    diff_seq: u64,
    diff_done_seq: u64,
    /// 16x1 R32_UINT：像素抖动统计累加器
    jitter_stat: GpuTex,
    jitter_staging: ID3D11Texture2D,
    jitter_init: bool,
    jitter_t0: Instant,
    samp: ID3D11SamplerState,
    cb: ID3D11Buffer,

    /// 全分辨率 RGBA：0 = A（上一真实帧）1 = B（当前真实帧）
    rgb: [GpuTex; 2],
    /// 光流分辨率亮度：0 = A 1 = B
    luma: [GpuTex; 2],
    /// 时间预测场（上一对帧的光流）：0 = A->B 1 = B->A
    pred: [GpuTex; 2],
    /// 当前对的逐像素光流场：0 = A->B 1 = B->A
    dense: [GpuTex; 2],
    // v1.1.3：四层 pyrDown 抗混叠金字塔亮度（R16_FLOAT 保留面积均值小数精度）与共享中间流缓冲
    pyr_luma: [[GpuTex; 2]; 4],
    pyr_flow_raw: [GpuTex; 4],
    pyr_flow_med: [GpuTex; 4],
    /// 显式遮挡 mask（光流分辨率 R16G16_FLOAT：R=A->B 遮挡置信度，G=B->A）
    occl: GpuTex,
    /// 预 Blur 后的遮挡 mask（v1.0.66：5-tap 十字加权在光流分辨率每对帧一次，
    /// blend 单次采样；权重与旧版 blend 内逐像素 5-tap 一致）
    occl_blur: GpuTex,
    /// 双向流遮挡平滑开关（false 时 blend 走 v1.0.60 原路径，mask pass 不执行）
    pub occlusion_enabled: bool,
    /// 合成输出（全分辨率 RGBA），管线自持，避免每帧分配
    out: GpuTex,

    pub full_w: u32,
    pub full_h: u32,
    pub flow_w: u32,
    pub flow_h: u32,
    /// 是否已有一对帧的光流可用
    pub ready: bool,
    /// 最近一次「光流 + 合成」提交耗时（毫秒，CPU 侧含 GPU 同步点）
    pub last_ms: f32,
    /// 当前修正搜索半径（质量档决定，切镜饱和判定也用它）
    flow_radius: i32,
    /// 累计生成帧数
    pub generated: u64,

    // ---- DIS 光流引擎资源（层 0..5 对应缩放 1, 2, 4, 8, 16, 32）----
    cs_dis_down: ID3D11ComputeShader,
    cs_dis_grad: ID3D11ComputeShader,
    cs_dis_tensor: ID3D11ComputeShader,
    cs_dis_init_s: ID3D11ComputeShader,
    cs_dis_prop: ID3D11ComputeShader,
    cs_dis_dens: ID3D11ComputeShader,
    cs_dis_vr_prep: ID3D11ComputeShader,
    cs_dis_vr_derivs: ID3D11ComputeShader,
    cs_dis_vr_coeff: ID3D11ComputeShader,
    cs_dis_vr_sor: ID3D11ComputeShader,
    cs_dis_up_next: ID3D11ComputeShader,
    cs_dis_out: ID3D11ComputeShader,
    /// 6 层 DIS 专属亮度金字塔（尺寸严格按 OpenCV calc 的 floor 链） [层][槽位 0=A 1=B]
    dis_luma: Vec<[GpuTex; 2]>,
    dis_grad: Vec<GpuTex>,
    dis_invh: Vec<GpuTex>,
    dis_gmean: Vec<GpuTex>,
    dis_u: Vec<GpuTex>,
    dis_w: Vec<GpuTex>,
    dis_sp: Vec<[GpuTex; 2]>,
    dis_vr: Vec<DisVrTex>,
}

const FULL_FMT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
const LUMA_FMT: DXGI_FORMAT = DXGI_FORMAT_R8_UNORM;
const FLOW_FMT: DXGI_FORMAT = DXGI_FORMAT_R16G16_FLOAT;
const PYR_LUMA_FMT: DXGI_FORMAT = DXGI_FORMAT_R16_FLOAT;

impl Interp {
    /// 创建全部 GPU 资源。`flow_scale` 是光流分辨率相对全分辨率的比例（0.25~1.0）。
    pub unsafe fn new(
        device: &ID3D11Device,
        full_w: u32,
        full_h: u32,
        flow_scale: f32,
    ) -> Result<Interp, String> {
        let mut s = Interp::create_pipeline(device)?;
        s.alloc(device, full_w, full_h, flow_scale)?;
        Ok(s)
    }

    unsafe fn create_pipeline(device: &ID3D11Device) -> Result<Interp, String> {
        fn cs(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11ComputeShader, String> {
            let mut o: Option<ID3D11ComputeShader> = None;
            unsafe {
                device
                    .CreateComputeShader(bytes, None, Some(&mut o))
                    .map_err(|e| format!("CreateComputeShader: {}", e))?
            };
            o.ok_or_else(|| "CreateComputeShader null".to_string())
        }
        // 诊断开关：设置 RUSTDY_SHADERS_DIR 时从磁盘读取 .cso 便于着色器快速迭代；
        // 未设置时全部使用 include_bytes! 内置字节（发布单文件行为不变）。
        let dir = std::env::var("RUSTDY_SHADERS_DIR").ok();
        let load = |name: &str, embedded: &'static [u8]| -> Result<ID3D11ComputeShader, String> {
            if let Some(d) = &dir {
                let p = format!("{}\\{}", d, name);
                let bytes = std::fs::read(&p).map_err(|e| format!("read {}: {}", p, e))?;
                cs(device, &bytes)
            } else {
                cs(device, embedded)
            }
        };
        let cs_nv12 = load("nv12_rgb.cso", CS_NV12_RGB)?;
        let cs_down = load("y_down.cso", CS_Y_DOWN)?;
        let cs_predict = load("flow_predict.cso", CS_FLOW_PREDICT)?;
        let cs_pyr_down = load("pyr_down.cso", CS_PYR_DOWN)?;
        let cs_bm_coarse = load("bm_coarse.cso", CS_BM_COARSE)?;
        let cs_bm_refine = load("bm_refine.cso", CS_BM_REFINE)?;
        let cs_smooth = load("flow_smooth.cso", CS_FLOW_SMOOTH)?;
        let cs_flow_blur = load("flow_blur.cso", CS_FLOW_BLUR)?;
        let cs_occl_mask = load("occl_mask.cso", CS_OCCL_MASK)?;
        let cs_occl_blur = load("occl_blur.cso", CS_OCCL_BLUR)?;
        let cs_blend = load("blend.cso", CS_BLEND)?;
        let cs_blend_q = load("blend_q.cso", CS_BLEND_Q)?;
        let cs_cut = load("cut.cso", CS_CUT)?;
        let cs_diff = load("diff.cso", CS_DIFF)?;
        let cs_jitter = load("jitter.cso", CS_JITTER)?;
        let cs_jitter_flow = load("jitter_flow.cso", CS_JITTER_FLOW)?;
        let cs_dis_down = load("dis_down.cso", CS_DIS_DOWN)?;
        let cs_dis_grad = load("dis_grad.cso", CS_DIS_GRAD)?;
        let cs_dis_tensor = load("dis_tensor.cso", CS_DIS_TENSOR)?;
        let cs_dis_init_s = load("dis_init_s.cso", CS_DIS_INIT_S)?;
        let cs_dis_prop = load("dis_prop.cso", CS_DIS_PROP)?;
        let cs_dis_dens = load("dis_dens.cso", CS_DIS_DENS)?;
        let cs_dis_vr_prep = load("dis_vr_prep.cso", CS_DIS_VR_PREP)?;
        let cs_dis_vr_derivs = load("dis_vr_derivs.cso", CS_DIS_VR_DERIVS)?;
        let cs_dis_vr_coeff = load("dis_vr_coeff.cso", CS_DIS_VR_COEFF)?;
        let cs_dis_vr_sor = load("dis_vr_sor.cso", CS_DIS_VR_SOR)?;
        let cs_dis_up_next = load("dis_up_next.cso", CS_DIS_UP_NEXT)?;
        let cs_dis_out = load("dis_out.cso", CS_DIS_OUT)?;

        let jdesc = D3D11_TEXTURE2D_DESC {
            Width: 16,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R32_UINT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut jst: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&jdesc, None, Some(&mut jst))
            .map_err(|e| format!("interp jitter staging: {}", e))?;
        let jitter_staging = jst.ok_or("interp jitter staging null")?;
        // 预检帧差 staging：2x1 R32_UINT，读回 (sum*1024, count)。
        let ddesc = D3D11_TEXTURE2D_DESC {
            Width: 2,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R32_UINT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut dst: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&ddesc, None, Some(&mut dst))
            .map_err(|e| format!("interp diff staging: {}", e))?;
        let diff_staging = dst.ok_or("interp diff staging null")?;
        // 切镜/光流可靠性统计 staging：4x1 R32_UINT（v1.1.1 由 2 元扩到 4 元：
        // [0]=sum(min 帧差) [1]=cnt [2]=sum(原始帧差) [3]=sum(前向 warp 残差)），常驻复用。
        let mut cdesc = ddesc;
        cdesc.Width = 4;
        let mut cst: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&cdesc, None, Some(&mut cst))
            .map_err(|e| format!("interp cut staging: {}", e))?;
        let cut_staging = cst.ok_or("interp cut staging null")?;

        let sd = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut samp: Option<ID3D11SamplerState> = None;
        device
            .CreateSamplerState(&sd, Some(&mut samp))
            .map_err(|e| format!("interp CreateSamplerState: {}", e))?;
        let samp = samp.ok_or("interp sampler null")?;

        let bd = D3D11_BUFFER_DESC {
            ByteWidth: 80, // 5 x float4
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut cb: Option<ID3D11Buffer> = None;
        device
            .CreateBuffer(&bd, None, Some(&mut cb))
            .map_err(|e| format!("interp CreateBuffer: {}", e))?;
        let cb = cb.ok_or("interp cbuffer null")?;

        // 占位纹理：alloc() 会用真实尺寸重建
        let ph = |d: &ID3D11Device| -> Result<GpuTex, String> {
            GpuTex::new(d, 1, 1, LUMA_FMT)
        };
        let ph16 = |d: &ID3D11Device| -> Result<GpuTex, String> {
            GpuTex::new(d, 1, 1, PYR_LUMA_FMT)
        };
        Ok(Interp {
            cs_nv12,
            cs_down,
            cs_predict,
            cs_pyr_down,
            cs_bm_coarse,
            cs_bm_refine,
            cs_smooth,
            cs_flow_blur,
            cs_occl_mask,
            cs_occl_blur,
            cs_blend,
            cs_blend_q,
            cs_cut,
            cs_diff,
            cs_jitter,
            cs_jitter_flow,
            cut_stat: GpuTex::new(device, 4, 1, DXGI_FORMAT_R32_UINT)?,
            cut_staging,
            diff_stat: GpuTex::new(device, 2, 1, DXGI_FORMAT_R32_UINT)?,
            diff_staging,
            diff_pending: false,
            diff_err: 0,
            last_diff: None,
            diff_seq: 0,
            diff_done_seq: 0,
            jitter_stat: GpuTex::new(device, 16, 1, DXGI_FORMAT_R32_UINT)?,
            jitter_staging,
            jitter_init: false,
            jitter_t0: Instant::now(),
            samp,
            cb,
            rgb: [GpuTex::new(device, 1, 1, FULL_FMT)?, GpuTex::new(device, 1, 1, FULL_FMT)?],
            luma: [ph(device)?, ph(device)?],
            pred: [GpuTex::new(device, 1, 1, FLOW_FMT)?, GpuTex::new(device, 1, 1, FLOW_FMT)?],
            dense: [GpuTex::new(device, 1, 1, FLOW_FMT)?, GpuTex::new(device, 1, 1, FLOW_FMT)?],
            pyr_luma: [
                [ph16(device)?, ph16(device)?],
                [ph16(device)?, ph16(device)?],
                [ph16(device)?, ph16(device)?],
                [ph16(device)?, ph16(device)?],
            ],
            pyr_flow_raw: [
                GpuTex::new(device, 1, 1, FLOW_FMT)?, GpuTex::new(device, 1, 1, FLOW_FMT)?,
                GpuTex::new(device, 1, 1, FLOW_FMT)?, GpuTex::new(device, 1, 1, FLOW_FMT)?,
            ],
            pyr_flow_med: [
                GpuTex::new(device, 1, 1, FLOW_FMT)?, GpuTex::new(device, 1, 1, FLOW_FMT)?,
                GpuTex::new(device, 1, 1, FLOW_FMT)?, GpuTex::new(device, 1, 1, FLOW_FMT)?,
            ],
            occl: GpuTex::new(device, 1, 1, FLOW_FMT)?,
            occl_blur: GpuTex::new(device, 1, 1, FLOW_FMT)?,
            occlusion_enabled: true,
            out: GpuTex::new(device, 1, 1, FULL_FMT)?,
            full_w: 1,
            full_h: 1,
            flow_w: 1,
            flow_h: 1,
            flow_radius: 2,
            ready: false,
            last_ms: 0.0,
            generated: 0,
            cs_dis_down,
            cs_dis_grad,
            cs_dis_tensor,
            cs_dis_init_s,
            cs_dis_prop,
            cs_dis_dens,
            cs_dis_vr_prep,
            cs_dis_vr_derivs,
            cs_dis_vr_coeff,
            cs_dis_vr_sor,
            cs_dis_up_next,
            cs_dis_out,
            dis_luma: Vec::new(),
            dis_grad: Vec::new(),
            dis_invh: Vec::new(),
            dis_gmean: Vec::new(),
            dis_u: Vec::new(),
            dis_w: Vec::new(),
            dis_sp: Vec::new(),
            dis_vr: Vec::new(),
        })
    }

    /// 按新尺寸重建全部纹理。分辨率或 flow_scale 变化时调用。
    pub unsafe fn alloc(
        &mut self,
        device: &ID3D11Device,
        full_w: u32,
        full_h: u32,
        flow_scale: f32,
    ) -> Result<(), String> {
        let fw = (((full_w as f32) * flow_scale).round() as u32).max(16).min(full_w.max(16));
        let fh = (((full_h as f32) * flow_scale).round() as u32).max(16).min(full_h.max(16));
        if self.full_w == full_w && self.full_h == full_h && self.flow_w == fw && self.flow_h == fh {
            return Ok(());
        }
        // 只有真的重建纹理时才丢弃帧差预检状态；不要放在函数开头（每帧都会调用 alloc）。
        self.diff_pending = false;
        self.last_diff = None;
        self.diff_seq = 0;
        self.diff_done_seq = 0;
        self.rgb = [
            GpuTex::new(device, full_w, full_h, FULL_FMT)?,
            GpuTex::new(device, full_w, full_h, FULL_FMT)?,
        ];
        self.luma = [
            GpuTex::new(device, fw, fh, LUMA_FMT)?,
            GpuTex::new(device, fw, fh, LUMA_FMT)?,
        ];
        // 1.0.18：光流改为「时间预测 + 小范围修正 + 中值平滑」三段，
        // 不再需要 16x16 粗块场与 8x8 细块场，全部在光流分辨率上逐像素计算。
        self.pred = [
            GpuTex::new(device, fw, fh, FLOW_FMT)?,
            GpuTex::new(device, fw, fh, FLOW_FMT)?,
        ];
        self.dense = [
            GpuTex::new(device, fw, fh, FLOW_FMT)?,
            GpuTex::new(device, fw, fh, FLOW_FMT)?,
        ];
        // 逐级 pyrDown 输出尺寸 (w+1)/2，与 Python cv2.pyrDown 严格一致
        let mut pdims = [(fw, fh); 4];
        for l in 1..4 {
            pdims[l] = ((pdims[l - 1].0 + 1) / 2, (pdims[l - 1].1 + 1) / 2);
        }
        for l in 0..4 {
            let (lw, lh) = pdims[l];
            self.pyr_luma[l] = [GpuTex::new(device, lw, lh, PYR_LUMA_FMT)?, GpuTex::new(device, lw, lh, PYR_LUMA_FMT)?];
            self.pyr_flow_raw[l] = GpuTex::new(device, lw, lh, FLOW_FMT)?;
            self.pyr_flow_med[l] = GpuTex::new(device, lw, lh, FLOW_FMT)?;
        }
        self.occl = GpuTex::new(device, fw, fh, FLOW_FMT)?;
        self.occl_blur = GpuTex::new(device, fw, fh, FLOW_FMT)?;
        self.out = GpuTex::new(device, full_w, full_h, FULL_FMT)?;
        self.full_w = full_w;
        self.full_h = full_h;
        self.flow_w = fw;
        self.flow_h = fh;
        self.ready = false;
        self.jitter_init = false;
        self.jitter_t0 = Instant::now();

        // DIS 亮度金字塔：l0 = (fw, fh)，逐级 floor(/2)，与 OpenCV I0s 尺寸链一致
        let mut dims = [(fw, fh); 6];
        for l in 1..6 {
            dims[l] = (dims[l - 1].0 / 2, dims[l - 1].1 / 2);
        }
        self.dis_luma.clear();
        self.dis_grad.clear();
        self.dis_invh.clear();
        self.dis_gmean.clear();
        self.dis_u.clear();
        self.dis_w.clear();
        self.dis_sp.clear();
        self.dis_vr.clear();
        const F4FMT: DXGI_FORMAT = DXGI_FORMAT_R32G32B32A32_FLOAT;
        for l in 0..6 {
            let (lw, lh) = dims[l];
            self.dis_luma.push([
                GpuTex::new(device, lw, lh, PYR_LUMA_FMT)?,
                GpuTex::new(device, lw, lh, PYR_LUMA_FMT)?,
            ]);
            self.dis_grad.push(GpuTex::new(device, lw, lh, FLOW_FMT)?);
            let ws = (1 + lw.saturating_sub(8) / 3).max(1);
            let hs = (1 + lh.saturating_sub(8) / 3).max(1);
            self.dis_invh.push(GpuTex::new(device, ws, hs, F4FMT)?);
            self.dis_gmean.push(GpuTex::new(device, ws, hs, F4FMT)?);
            self.dis_u.push(GpuTex::new(device, lw, lh, FLOW_FMT)?);
            self.dis_w.push(GpuTex::new(device, lw, lh, FLOW_FMT)?);
            self.dis_sp.push([
                GpuTex::new(device, ws, hs, FLOW_FMT)?,
                GpuTex::new(device, ws, hs, FLOW_FMT)?,
            ]);
            // l=1..5 预分配变分缓冲以支持 finest_l=1/2 热切换；l=0 仅占位
            if l >= 1 {
                self.dis_vr.push(DisVrTex::new(device, lw, lh)?);
            } else {
                self.dis_vr.push(DisVrTex::new(device, 1, 1)?);
            }
        }
        Ok(())
    }

    fn groups(w: u32, h: u32, gx: u32, gy: u32) -> (u32, u32) {
        (w.div_ceil(gx), h.div_ceil(gy))
    }

    unsafe fn update_cb(&self, ctx: &ID3D11DeviceContext, data: [f32; 20]) -> Result<(), String> {
        let res: ID3D11Resource = self.cb.cast().map_err(|e| e.to_string())?;
        ctx.UpdateSubresource(&res, 0, None, data.as_ptr() as *const c_void, 0, 0);
        Ok(())
    }

    /// 把一张 NV12 解码帧（texture-array slice 或独立 2D 纹理）转成全分辨率 RGBA 并降采样亮度，
    /// 结果写入 slot 0（A）或 1（B）。
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn upload(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        slot: usize,
        tex_raw: *mut c_void,
        slice: u32,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
        params: &[f32; 8],
    ) -> Result<(), String> {
        if slot > 1 {
            return Err("interp slot must be 0 or 1".into());
        }
        let tex: ID3D11Texture2D = Interface::from_raw(tex_raw);
        let res: ID3D11Resource = tex.cast().map_err(|e| format!("interp nv12 cast: {}", e))?;

        let mk = |fmt: DXGI_FORMAT| -> Result<ID3D11ShaderResourceView, String> {
            let mut d: D3D11_SHADER_RESOURCE_VIEW_DESC = std::mem::zeroed();
            d.Format = fmt;
            if slice == u32::MAX {
                d.ViewDimension = windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION(4);
                d.Anonymous.Texture2D = D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 };
            } else {
                d.ViewDimension = windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION(5);
                d.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    FirstArraySlice: slice,
                    ArraySize: 1,
                };
            }
            let mut o: Option<ID3D11ShaderResourceView> = None;
            device
                .CreateShaderResourceView(&res, Some(&d), Some(&mut o))
                .map_err(|e| format!("interp nv12 SRV: {}", e))?;
            o.ok_or_else(|| "interp nv12 SRV null".to_string())
        };
        let srv_y = mk(DXGI_FORMAT_R8_UNORM)?;
        let srv_uv = mk(DXGI_FORMAT_R8G8_UNORM)?;
        std::mem::forget(tex);
        // 解码器 D3D11VA 纹理带对齐填充（tex_w/tex_h 可能大于可见 fw/fh），
        // NV12→RGBA 必须按真实纹理尺寸取样（与真实帧上屏 nv12_ps 的 uvscale 一致），
        // 否则合成帧相对真实帧纵向/横向缩放错位，播放时上下跳动。
        let sw = if tex_w > 0 { tex_w } else { fw };
        let sh = if tex_h > 0 { tex_h } else { fh };
        self.upload_planes_sized(ctx, slot, &srv_y, &srv_uv, params, sw, sh)
    }

    /// 核心上传：按源纹理真实尺寸 src_w/src_h 取样可见 fw x fh 区域。
    pub unsafe fn upload_planes_sized(
        &mut self,
        ctx: &ID3D11DeviceContext,
        slot: usize,
        srv_y: &ID3D11ShaderResourceView,
        srv_uv: &ID3D11ShaderResourceView,
        params: &[f32; 8],
        src_w: i32,
        src_h: i32,
    ) -> Result<(), String> {
        if slot > 1 {
            return Err("interp slot must be 0 or 1".into());
        }

        // v1.1.3：删除旧的「在 upload(slot=1) 开头懒读回上一对 staging」逻辑——
        // 那段代码在每次上传当前对 C 之前读回的永远是上一对 (B_{n-1}, C_{n-1}) 的帧差，
        // 用它决定当前对是否静止跳过会误冻「静止->运动」第一对（滞后 1 对波纹顿挫）。
        // 当前对帧差统一由 upload 完成后立即调用 poll_current_diff() 非阻塞读取。

        // --- 1) NV12 -> RGBA（全分辨率）
        let mut cb = [0.0f32; 20];
        cb[0] = 0.0; // t 未用
        cb[1] = 0.0;
        cb[2] = 1.0 / src_w.max(1) as f32; // p0.z = 1/src_tex_w（含对齐 padding）
        cb[3] = 1.0 / src_h.max(1) as f32; // p0.w = 1/src_tex_h
        cb[4] = 1.0 / self.full_w as f32;
        cb[5] = 1.0 / self.full_h as f32;
        cb[6] = 1.0 / self.flow_w as f32;
        cb[7] = 1.0 / self.flow_h as f32;
        cb[12..16].copy_from_slice(&params[0..4]);
        cb[16..20].copy_from_slice(&params[4..8]);
        self.update_cb(ctx, cb)?;

        ctx.CSSetShader(&self.cs_nv12, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        ctx.CSSetShaderResources(0, Some(&[Some(srv_y.clone()), Some(srv_uv.clone())]));
        let uavs = [Some(self.rgb[slot].uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        let (gx, gy) = Self::groups(self.full_w, self.full_h, 8, 8);
        ctx.Dispatch(gx, gy, 1);
        ctx.CSSetShaderResources(0, Some(&[None, None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);

        // --- 2) Y -> 光流分辨率亮度（盒式降采样）
        ctx.CSSetShader(&self.cs_down, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        ctx.CSSetShaderResources(0, Some(&[Some(srv_y.clone())]));
        let uavs = [Some(self.luma[slot].uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        let (gx, gy) = Self::groups(self.flow_w, self.flow_h, 8, 8);
        ctx.Dispatch(gx, gy, 1);
        ctx.CSSetShaderResources(0, Some(&[None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);

        // --- 2b) 四层 pyrDown 金字塔亮度（pyr_luma[0] 面积均值 -> 逐级 5x5 高斯 2x 下采样）---
        {
            let w0 = self.pyr_luma[0][slot].w;
            let h0 = self.pyr_luma[0][slot].h;
            ctx.CSSetShader(&self.cs_down, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
            ctx.CSSetShaderResources(0, Some(&[Some(srv_y.clone())]));
            let uavs = [Some(self.pyr_luma[0][slot].uav.clone())];
            ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
            let (gx, gy) = Self::groups(w0, h0, 8, 8);
            ctx.Dispatch(gx, gy, 1);
            ctx.CSSetShaderResources(0, Some(&[None]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);

            ctx.CSSetShader(&self.cs_pyr_down, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
            for l in 1..4 {
                let dst_w = self.pyr_luma[l][slot].w;
                let dst_h = self.pyr_luma[l][slot].h;
                ctx.CSSetShaderResources(5, Some(&[Some(self.pyr_luma[l - 1][slot].srv.clone())]));
                let uavs = [Some(self.pyr_luma[l][slot].uav.clone())];
                ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
                let (gx, gy) = Self::groups(dst_w, dst_h, 8, 8);
                ctx.Dispatch(gx, gy, 1);
                ctx.CSSetShaderResources(5, Some(&[None]));
                ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);
            }
        }

        // --- 3) 预检：32x18 缩略平均帧差（异步写 staging，本对 upload 后立即 poll_current_diff 读取）
        if slot == 1 {
            ctx.ClearUnorderedAccessViewUint(&self.diff_stat.uav, &[0, 0, 0, 0]);
            ctx.CSSetShader(&self.cs_diff, None);
            ctx.CSSetShaderResources(
                0,
                Some(&[
                    Some(self.luma[0].srv.clone()),
                    Some(self.luma[1].srv.clone()),
                ]),
            );
            let uavs = [Some(self.diff_stat.uav.clone())];
            ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
            ctx.Dispatch(1, 1, 1);
            ctx.CSSetShaderResources(0, Some(&[None, None]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);
            let src: ID3D11Resource = self.diff_stat.tex.cast().map_err(|e| e.to_string())?;
            let dst: ID3D11Resource = self.diff_staging.cast().map_err(|e| e.to_string())?;
            ctx.CopyResource(&dst, &src);
            self.diff_pending = true;
            self.diff_seq = self.diff_seq.wrapping_add(1);
        }
        Ok(())
    }

    /// 最近读回的一对缩略平均帧差（供诊断/自检兼容读取）。
    pub fn last_diff(&self) -> Option<f32> {
        self.last_diff
    }

    /// v1.1.3：非阻塞读取「本次 upload(slot=1) 刚提交计算的当前对 (A,B) 帧差」，无 1 对滞后。
    /// 仅在本次 CopyResource 已完成且成功 Map 时返回 Some(平均灰阶差 0..255)，且每个序号只返回一次；
    /// GPU 尚未写完（DXGI_ERROR_WAS_STILL_DRAWING）返回 None（调用方本次保守不跳过；下一次
    /// upload(slot=1) 会提交新对并递增序号，绝不会把上一对旧结果冒充当前对返回）。
    pub unsafe fn poll_current_diff(&mut self, ctx: &ID3D11DeviceContext) -> Option<f32> {
        if !self.diff_pending || self.diff_seq == 0 || self.diff_done_seq == self.diff_seq {
            return None;
        }
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // D3D11_MAP_FLAG_DO_NOT_WAIT = 0x100000
        match ctx.Map(&self.diff_staging, 0, D3D11_MAP_READ, 0x100000, Some(&mut m)) {
            Ok(()) => {
                let p = m.pData as *const u32;
                let raw_sum = *p;
                let cnt = *p.add(1) as f64;
                ctx.Unmap(&self.diff_staging, 0);
                self.diff_done_seq = self.diff_seq;
                self.diff_pending = false;
                let val = if cnt > 0.0 {
                    Some((raw_sum as f64 / 1024.0 / cnt) as f32)
                } else {
                    None
                };
                self.last_diff = val;
                val
            }
            Err(e) if e.code().0 as u32 == 0x887A000A => {
                // GPU 仍在执行本次统计：本次调用返回 None（调用方保守不跳过），保留 pending。
                None
            }
            Err(e) => {
                self.diff_done_seq = self.diff_seq;
                self.diff_pending = false;
                self.diff_err += 1;
                if self.diff_err <= 3 {
                    crate::logln!("[interp] diff poll error n={}: {}", self.diff_err, e);
                }
                None
            }
        }
    }

    /// 核心上传（自检用）：源纹理尺寸与可见区域一致（无解码器 padding）。
    pub unsafe fn upload_planes(
        &mut self,
        ctx: &ID3D11DeviceContext,
        slot: usize,
        srv_y: &ID3D11ShaderResourceView,
        srv_uv: &ID3D11ShaderResourceView,
        params: &[f32; 8],
    ) -> Result<(), String> {
        let (w, h) = (self.full_w as i32, self.full_h as i32);
        self.upload_planes_sized(ctx, slot, srv_y, srv_uv, params, w, h)
    }

    /// 自检/诊断：读回指定 slot 的全分辨率 RGBA（用于验证 A/B 乒乓语义）。
    pub unsafe fn read_slot_rgba(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        slot: usize,
    ) -> Result<Vec<u8>, String> {
        let tex = &self.rgb[slot];
        let (w, h) = (tex.w, tex.h);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: FULL_FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("slot staging: {}", e))?;
        let staging = staging.ok_or("slot staging null")?;
        let src: ID3D11Resource = tex.tex.cast().map_err(|e| e.to_string())?;
        let dst: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst, &src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("slot Map: {}", e))?;
        let row = (w * 4) as usize;
        let mut out = vec![0u8; row * h as usize];
        for r in 0..h as usize {
            let p = (m.pData as *const u8).add(r * m.RowPitch as usize);
            std::ptr::copy_nonoverlapping(p, out.as_mut_ptr().add(r * row), row);
        }
        ctx.Unmap(&dst, 0);
        Ok(out)
    }

    /// 自检/诊断：读回光流分辨率亮度平面（R8）的统计，用于确认降采样正确。
    pub unsafe fn read_luma_stats(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        slot: usize,
    ) -> Result<(f32, f32, f32), String> {
        let tex = &self.luma[slot];
        let (w, h) = (tex.w, tex.h);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: LUMA_FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("luma staging: {}", e))?;
        let staging = staging.ok_or("luma staging null")?;
        let src: ID3D11Resource = tex.tex.cast().map_err(|e| e.to_string())?;
        let dst: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst, &src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("luma Map: {}", e))?;
        let mut mn = 255f32;
        let mut mx = 0f32;
        let mut sum = 0f64;
        for r in 0..h as usize {
            let row = (m.pData as *const u8).add(r * m.RowPitch as usize);
            for c in 0..w as usize {
                let v = *row.add(c) as f32;
                mn = mn.min(v);
                mx = mx.max(v);
                sum += v as f64;
            }
        }
        ctx.Unmap(&dst, 0);
        Ok((mn, mx, (sum / (w * h) as f64) as f32))
    }

    pub fn set_occlusion_enabled(&mut self, on: bool) {
        self.occlusion_enabled = on;
    }


    unsafe fn dispatch_occlusion_mask(&self, ctx: &ID3D11DeviceContext) -> Result<(), String> {
        let mut cb = [0.0f32; 20];
        cb[0] = self.full_w as f32 / self.flow_w.max(1) as f32; // flowToFull px
        cb[1] = 1.0 / self.flow_w.max(1) as f32;
        cb[2] = 1.0 / self.flow_h.max(1) as f32;
        self.update_cb(ctx, cb)?;
        ctx.CSSetShader(&self.cs_occl_mask, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        // t2 = 前向流 dense[0]，t3 = 后向流 dense[1]
        ctx.CSSetShaderResources(
            2,
            Some(&[Some(self.dense[0].srv.clone()), Some(self.dense[1].srv.clone())]),
        );
        let uavs = [Some(self.occl.uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        let (gx, gy) = Self::groups(self.flow_w, self.flow_h, 8, 8);
        ctx.Dispatch(gx, gy, 1);
        ctx.CSSetShaderResources(2, Some(&[None, None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);

        // v1.0.66：mask 预 Blur（5-tap 十字加权，光流分辨率每对帧一次）。
        // blend 端从 5 次全分辨率采样降为 1 次；权重在 shader 内与旧版一致。
        ctx.CSSetShader(&self.cs_occl_blur, None);
        ctx.CSSetShaderResources(4, Some(&[Some(self.occl.srv.clone())]));
        let uavs = [Some(self.occl_blur.uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        ctx.Dispatch(gx, gy, 1);
        ctx.CSSetShaderResources(4, Some(&[None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);
        Ok(())
    }

    /// 画面诊断：切镜统计 + 光流可靠性分子/分母（一次 GPU 扫描同时产出）。
    /// - score：平均 min(原始帧差, 运动补偿残差)（0..255 亮度域）→ 切镜判据（旧口径）
    /// - raw_avg：平均原始帧差 |A-B|（0..255）→ 光流“解释能力”的分母
    /// - comp_avg：平均前向 warp 残差 |A(x)-B(x+mv)|（0..255）→ 分子
    ///
    /// 可靠性 ratio = comp_avg / raw_avg：快速运动追不上（残余≈原始帧差）时趋近 1，
    /// 此时合成帧必然撕裂/涂抹，调用方应跳过本对合成改显示真实帧（CutStat::flow_unreliable）。
    pub unsafe fn cut_stats(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
    ) -> Result<CutStat, String> {
        let _ = device; // v1.0.66：staging 常驻后不再需要 device；保留签名兼容调用方
        // 切镜检测直接复用本对帧已算好的双向光流，不再重算一次零预测场。
        // 之前这里调用 flow_direction(ctx, 0, true, 4)：
        //   1) 每对帧多跑一遍前向光流，GPU 开销翻倍；
        //   2) 用 first_pair=true 覆盖 dense[0]/pred[0]，把时间预测场清掉，
        //      前向/后向光流一个有小范围修正、一个没有，合成场逐帧不一致，
        //      直接造成画面边缘重影与闪烁。
        let mut cb = [0.0f32; 20];
        cb[6] = 1.0 / self.flow_w as f32;
        cb[7] = 1.0 / self.flow_h as f32;
        self.update_cb(ctx, cb)?;

        // 原子累加前必须清零
        ctx.ClearUnorderedAccessViewUint(&self.cut_stat.uav, &[0, 0, 0, 0]);

        ctx.CSSetShader(&self.cs_cut, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        // cs_cut 需要四张图：t0=luma A, t1=luma B, t2=前向光流, t3=后向光流
        ctx.CSSetShaderResources(
            0,
            Some(&[
                Some(self.luma[0].srv.clone()),
                Some(self.luma[1].srv.clone()),
                Some(self.dense[0].srv.clone()),
                Some(self.dense[1].srv.clone()),
            ]),
        );
        let uavs = [Some(self.cut_stat.uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        ctx.Dispatch(1, 1, 1);
        ctx.CSSetShaderResources(0, Some(&[None, None, None, None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);

        // v1.0.66：staging 常驻复用（旧版每对帧 CreateTexture2D 一次，驱动分配开销
        // 在 CPU 侧每对帧白付一次）；读回语义不变，仍为同步 Map。
        let src: ID3D11Resource = self.cut_stat.tex.cast().map_err(|e| e.to_string())?;
        let dst: ID3D11Resource = self.cut_staging.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst, &src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("cut Map: {}", e))?;
        let p = m.pData as *const u32;
        let sum = *p as f64 / 1024.0;
        let cnt = *p.add(1) as f64;
        let raw_sum = *p.add(2) as f64 / 1024.0;
        let comp_sum = *p.add(3) as f64 / 1024.0;
        ctx.Unmap(&dst, 0);
        // texLA/texLB 是 R8_UNORM 的 Texture2D<float>，Load 返回 0..1 归一化值；
        // 统一换算回 0..255 亮度域，与调用方阈值（12.0）同单位。
        if cnt > 0.0 {
            Ok(CutStat {
                score: ((sum / cnt) * 255.0) as f32,
                raw_avg: ((raw_sum / cnt) * 255.0) as f32,
                comp_avg: ((comp_sum / cnt) * 255.0) as f32,
            })
        } else {
            Ok(CutStat::default())
        }
    }

    /// 场景切换检测：返回全图平均 |A-B|（0..255 亮度域）。
    /// 数值明显偏高（默认阈值 12）说明跨镜头，调用方应跳过插帧，否则会生成跨镜头鬼影。
    pub unsafe fn cut_score(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
    ) -> Result<f32, String> {
        Ok(self.cut_stats(device, ctx)?.score)
    }

    /// 用已上传的 A/B 两帧重算双向光流。每对真实帧只调用一次。
    /// 重算双向光流。每对真实帧调用一次。
    ///
    /// `radius`：修正搜索半径（光流像素）。质量档决定，默认 2（25 候选 × 5 taps）。
    /// `first_pair`：无历史预测可用时置 true，预测场输出零。
    pub unsafe fn solve_flow(
        &mut self,
        ctx: &ID3D11DeviceContext,
        radius: i32,
        first_pair: bool,
    ) -> Result<(), String> {
        self.flow_radius = radius.clamp(1, 4);
        // 默认使用 DIS 光流（非折叠、运动边界保形）；RUSTDY_FLOW_ENGINE=bm 可切回旧块匹配用于 A/B 对照
        let use_dis = match std::env::var("RUSTDY_FLOW_ENGINE") {
            Ok(v) => {
                let lv = v.to_ascii_lowercase();
                !(lv == "bm" || lv == "block" || lv == "legacy" || lv == "0")
            }
            Err(_) => true,
        };
        if use_dis && self.dis_luma.len() == 6 {
            self.solve_flow_dis(ctx)?;
        } else {
            self.flow_direction(ctx, 0, first_pair, radius)?;
            self.flow_direction(ctx, 1, first_pair, radius)?;
        }
        // v1.1.3：遮挡/可见性在合成着色器内用双向光流往返一致性内联计算，不再单独跑 occl_mask pass。
        self.ready = true;
        Ok(())
    }

    /// 清理 DIS 使用的 SRV(t12..t17) 与 UAV(u1..u8) 槽位，避免同纹理读写绑定冲突。
    unsafe fn clear_dis_slots(ctx: &ID3D11DeviceContext) {
        ctx.CSSetShaderResources(12, Some(&[None, None, None, None, None, None]));
        let none_uav: [Option<ID3D11UnorderedAccessView>; 7] = [const { None }; 7];
        ctx.CSSetUnorderedAccessViews(1, 7, Some(none_uav.as_ptr()), None);
    }

    /// 完整双向 DIS 光流：构建共享亮度金字塔，再分别解算 A->B (dense[0]) 与 B->A (dense[1])。
    unsafe fn solve_flow_dis(&mut self, ctx: &ID3D11DeviceContext) -> Result<(), String> {
        // 1) 亮度金字塔：从 self.luma[src] 逐级面积均值下采样到 dis_luma[1..=5][src]
        ctx.CSSetShader(&self.cs_dis_down, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        for slot in 0..2 {
            for l in 1..6usize {
                let src_srv = if l == 1 {
                    self.luma[slot].srv.clone()
                } else {
                    self.dis_luma[l - 1][slot].srv.clone()
                };
                ctx.CSSetShaderResources(12, Some(&[Some(src_srv)]));
                // cs_dis_down 写出到 dOutF : register(u1)
                let uavs = [Some(self.dis_luma[l][slot].uav.clone())];
                ctx.CSSetUnorderedAccessViews(1, 1, Some(uavs.as_ptr()), None);
                let (w, h) = (self.dis_luma[l][slot].w, self.dis_luma[l][slot].h);
                let (gx, gy) = Self::groups(w, h, 8, 8);
                ctx.Dispatch(gx, gy, 1);
                Self::clear_dis_slots(ctx);
            }
        }
        self.solve_flow_dis_dir(ctx, 0, 0, 1)?;
        self.solve_flow_dis_dir(ctx, 1, 1, 0)?;
        Ok(())
    }

    /// 单方向 DIS：dir=0 表示 A->B (src=0, dst=1)，输出写入 dense[dir]（光流网格像素单位）。
    unsafe fn solve_flow_dis_dir(
        &self,
        ctx: &ID3D11DeviceContext,
        dir: usize,
        src: usize,
        dst: usize,
    ) -> Result<(), String> {
        let en = |k: &str, d: i32| -> i32 {
            std::env::var(k).ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(d)
        };
        let finest_l = en("RUSTDY_DIS_FINEST", 2).clamp(1, 4) as usize;
        // 最粗层：不大于 5 且满足 lw>=16 且 lh>=16 的最高层
        let mut coarsest_l = finest_l;
        for l in finest_l..=5 {
            let (lw, lh) = (self.dis_luma[l][0].w, self.dis_luma[l][0].h);
            if lw >= 16 && lh >= 16 {
                coarsest_l = l;
            }
        }

        // cb 基向量
        let mut cb = [0.0f32; 20];

        for l in (finest_l..=coarsest_l).rev() {
            let (lw, lh) = (self.dis_luma[l][0].w, self.dis_luma[l][0].h);
            let ws = self.dis_invh[l].w;
            let hs = self.dis_invh[l].h;

            // a) 空间梯度 (t12 -> u5)
            ctx.CSSetShader(&self.cs_dis_grad, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
            ctx.CSSetShaderResources(12, Some(&[Some(self.dis_luma[l][src].srv.clone())]));
            let g_uav = [Some(self.dis_grad[l].uav.clone())];
            ctx.CSSetUnorderedAccessViews(5, 1, Some(g_uav.as_ptr()), None);
            let (gx, gy) = Self::groups(lw, lh, 8, 8);
            ctx.Dispatch(gx, gy, 1);
            Self::clear_dis_slots(ctx);

            // b) 结构张量逆 (t15 -> u3, u4)
            ctx.CSSetShader(&self.cs_dis_tensor, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetShaderResources(15, Some(&[Some(self.dis_grad[l].srv.clone())]));
            let t_uavs = [Some(self.dis_invh[l].uav.clone()), Some(self.dis_gmean[l].uav.clone())];
            // u3 = invH, u4 = gmean 连续两个槽
            ctx.CSSetUnorderedAccessViews(3, 2, Some(t_uavs.as_ptr()), None);
            let (gx, gy) = Self::groups(ws, hs, 8, 8);
            ctx.Dispatch(gx, gy, 1);
            Self::clear_dis_slots(ctx);

            // c) 初始化稀疏流 S：从先验稠密流 dis_u[l]（最粗层清零）
            if l == coarsest_l {
                ctx.ClearUnorderedAccessViewFloat(&self.dis_u[l].uav, &[0.0, 0.0, 0.0, 0.0]);
            }
            ctx.CSSetShader(&self.cs_dis_init_s, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetShaderResources(12, Some(&[Some(self.dis_u[l].srv.clone())]));
            let sp0_uav = [Some(self.dis_sp[l][0].uav.clone())];
            ctx.CSSetUnorderedAccessViews(5, 1, Some(sp0_uav.as_ptr()), None);
            let (gx, gy) = Self::groups(ws, hs, 8, 8);
            ctx.Dispatch(gx, gy, 1);
            Self::clear_dis_slots(ctx);

            // d) 多方向跳跃候选传播 + 牛顿下降（ping-pong dis_sp[l][0]/[1]）
            let prop_rounds: [(i32, i32, i32); 8] = [
                (4, 1, 1),
                (4, -1, 1),
                (2, 1, -1),
                (2, -1, -1),
                (1, 1, 1),
                (1, -1, -1),
                (1, -1, 1),
                (1, 1, -1),
            ];
            let n_prop = en("RUSTDY_DIS_PROP", 6).clamp(1, 8) as usize;
            let n_inner = en("RUSTDY_DIS_NINNER", 10).clamp(1, 20) as f32;
            let mut sp_cur = 0usize;
            ctx.CSSetShader(&self.cs_dis_prop, None);
            ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            for r in 0..n_prop {
                let (step, dx, dy) = prop_rounds[r];
                cb = [0.0f32; 20];
                cb[2] = step as f32;   // p0.z step
                cb[3] = n_inner;       // p0.w n_inner
                cb[4] = dx as f32;     // p1.x dir_x
                cb[5] = dy as f32;     // p1.y dir_y
                self.update_cb(ctx, cb)?;

                let next_sp = 1 - sp_cur;
                ctx.CSSetShaderResources(12, Some(&[Some(self.dis_sp[l][sp_cur].srv.clone())]));
                ctx.CSSetShaderResources(13, Some(&[Some(self.dis_luma[l][src].srv.clone())]));
                ctx.CSSetShaderResources(14, Some(&[Some(self.dis_luma[l][dst].srv.clone())]));
                ctx.CSSetShaderResources(15, Some(&[Some(self.dis_grad[l].srv.clone())]));
                ctx.CSSetShaderResources(16, Some(&[Some(self.dis_invh[l].srv.clone())]));
                ctx.CSSetShaderResources(17, Some(&[Some(self.dis_gmean[l].srv.clone())]));
                let uavs = [Some(self.dis_sp[l][next_sp].uav.clone())];
                ctx.CSSetUnorderedAccessViews(5, 1, Some(uavs.as_ptr()), None);
                let (gx, gy) = Self::groups(ws, hs, 8, 8);
                ctx.Dispatch(gx, gy, 1);
                Self::clear_dis_slots(ctx);
                sp_cur = next_sp;
            }

            // e) 致密化 dis_sp -> dis_w[l]
            ctx.CSSetShader(&self.cs_dis_dens, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetShaderResources(12, Some(&[Some(self.dis_sp[l][sp_cur].srv.clone())]));
            ctx.CSSetShaderResources(13, Some(&[Some(self.dis_luma[l][src].srv.clone())]));
            ctx.CSSetShaderResources(14, Some(&[Some(self.dis_luma[l][dst].srv.clone())]));
            let w_uav = [Some(self.dis_w[l].uav.clone())];
            ctx.CSSetUnorderedAccessViews(5, 1, Some(w_uav.as_ptr()), None);
            let (gx, gy) = Self::groups(lw, lh, 8, 8);
            ctx.Dispatch(gx, gy, 1);
            Self::clear_dis_slots(ctx);

            // f) 变分精修（TV-L1 + 梯度恒常性，红黑 SOR 求增量 dW）
            let vr = en("RUSTDY_DIS_VR", 1).clamp(0, 10);
            let sor_it = en("RUSTDY_DIS_SOR", 5).clamp(1, 12);
            let mut dw_idx = 0usize;
            if vr > 0 {
                let vrtx = &self.dis_vr[l];
                // f1) prep：算 averagedI、Iz 并清零 dw[0]（u1=avg, u6=iz, u5=dw[0]）
                ctx.CSSetShader(&self.cs_dis_vr_prep, None);
                ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                ctx.CSSetShaderResources(12, Some(&[Some(self.dis_w[l].srv.clone())]));
                ctx.CSSetShaderResources(13, Some(&[Some(self.dis_luma[l][src].srv.clone())]));
                ctx.CSSetShaderResources(14, Some(&[Some(self.dis_luma[l][dst].srv.clone())]));
                let uav_avg = [Some(vrtx.avg.uav.clone())];
                ctx.CSSetUnorderedAccessViews(1, 1, Some(uav_avg.as_ptr()), None);
                let p_uavs = [Some(vrtx.dw[0].uav.clone())];
                ctx.CSSetUnorderedAccessViews(5, 1, Some(p_uavs.as_ptr()), None);
                let uav_iz = [Some(vrtx.iz.uav.clone())];
                ctx.CSSetUnorderedAccessViews(6, 1, Some(uav_iz.as_ptr()), None);
                let (gx, gy) = Self::groups(lw, lh, 8, 8);
                ctx.Dispatch(gx, gy, 1);
                Self::clear_dis_slots(ctx);

                // f2) derivs：算 8 个导数（u3=d0, u4=d1, u8=d2）
                ctx.CSSetShader(&self.cs_dis_vr_derivs, None);
                ctx.CSSetShaderResources(12, Some(&[Some(vrtx.avg.srv.clone())]));
                ctx.CSSetShaderResources(13, Some(&[Some(vrtx.iz.srv.clone())]));
                let uav_d0 = [Some(vrtx.d0.uav.clone())];
                ctx.CSSetUnorderedAccessViews(3, 1, Some(uav_d0.as_ptr()), None);
                let uav_d1 = [Some(vrtx.d1.uav.clone())];
                ctx.CSSetUnorderedAccessViews(4, 1, Some(uav_d1.as_ptr()), None);
                let uav_d2 = [Some(vrtx.d2.uav.clone())];
                ctx.CSSetUnorderedAccessViews(2, 1, Some(uav_d2.as_ptr()), None);
                ctx.Dispatch(gx, gy, 1);
                Self::clear_dis_slots(ctx);

                for _it in 0..vr {
                    // f3) coeff：u3=a(A11,A12,A22,b2), u1=b1, u4=w(wL,wC,wU)
                    ctx.CSSetShader(&self.cs_dis_vr_coeff, None);
                    ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                    ctx.CSSetShaderResources(12, Some(&[Some(vrtx.d0.srv.clone())]));
                    ctx.CSSetShaderResources(13, Some(&[Some(vrtx.d1.srv.clone())]));
                    ctx.CSSetShaderResources(14, Some(&[Some(vrtx.d2.srv.clone())]));
                    ctx.CSSetShaderResources(15, Some(&[Some(vrtx.dw[dw_idx].srv.clone())]));
                    ctx.CSSetShaderResources(16, Some(&[Some(self.dis_w[l].srv.clone())]));
                    let uav_one = [Some(vrtx.b1.uav.clone())];
                    ctx.CSSetUnorderedAccessViews(1, 1, Some(uav_one.as_ptr()), None);
                    let uav_one = [Some(vrtx.a.uav.clone())];
                    ctx.CSSetUnorderedAccessViews(3, 1, Some(uav_one.as_ptr()), None);
                    let uav_one = [Some(vrtx.w.uav.clone())];
                    ctx.CSSetUnorderedAccessViews(4, 1, Some(uav_one.as_ptr()), None);
                    ctx.Dispatch(gx, gy, 1);
                    Self::clear_dis_slots(ctx);

                    // f4) SOR：红黑两轮 × sor_it
                    ctx.CSSetShader(&self.cs_dis_vr_sor, None);
                    ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                    for _s in 0..sor_it {
                        for color in 0..2i32 {
                            cb = [0.0f32; 20];
                            cb[12] = color as f32; // p3.x color: 0=红(偶), 1=黑(奇)
                            cb[13] = 1.6;          // p3.y omega
                            self.update_cb(ctx, cb)?;
                            let next_dw = 1 - dw_idx;
                            ctx.CSSetShaderResources(12, Some(&[Some(vrtx.a.srv.clone())]));
                            ctx.CSSetShaderResources(13, Some(&[Some(vrtx.b1.srv.clone())]));
                            ctx.CSSetShaderResources(14, Some(&[Some(vrtx.w.srv.clone())]));
                            ctx.CSSetShaderResources(15, Some(&[Some(vrtx.dw[dw_idx].srv.clone())]));
                            let uavs = [Some(vrtx.dw[next_dw].uav.clone())];
                            ctx.CSSetUnorderedAccessViews(5, 1, Some(uavs.as_ptr()), None);
                            let (gx2, gy2) = Self::groups(lw, lh, 8, 8);
                            ctx.Dispatch(gx2, gy2, 1);
                            Self::clear_dis_slots(ctx);
                            dw_idx = next_dw;
                        }
                    }
                }
            } else {
                // 不变分时 dW 清零，保持后续上采样/输出路径统一
                ctx.ClearUnorderedAccessViewFloat(&self.dis_vr[l].dw[0].uav, &[0.0, 0.0, 0.0, 0.0]);
                dw_idx = 0;
            }

            // g) 层输出：中间层上采样到 dis_u[l-1]，最细层写 dense[dir]
            let (cb_w, cb_h);
            ctx.CSSetShaderResources(12, Some(&[Some(self.dis_w[l].srv.clone())]));
            ctx.CSSetShaderResources(13, Some(&[Some(self.dis_vr[l].dw[dw_idx].srv.clone())]));
            if l > finest_l {
                cb_w = self.dis_u[l - 1].w;
                cb_h = self.dis_u[l - 1].h;
                ctx.CSSetShader(&self.cs_dis_up_next, None);
                ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
                let uavs = [Some(self.dis_u[l - 1].uav.clone())];
                ctx.CSSetUnorderedAccessViews(5, 1, Some(uavs.as_ptr()), None);
            } else {
                cb_w = self.flow_w;
                cb_h = self.flow_h;
                cb = [0.0f32; 20];
                cb[2] = (1u32 << finest_l) as f32; // p0.z = 1 << finest_l
                self.update_cb(ctx, cb)?;
                ctx.CSSetShader(&self.cs_dis_out, None);
                ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
                let uavs = [Some(self.dense[dir].uav.clone())];
                ctx.CSSetUnorderedAccessViews(5, 1, Some(uavs.as_ptr()), None);
            }
            let (gx, gy) = Self::groups(cb_w, cb_h, 8, 8);
            ctx.Dispatch(gx, gy, 1);
            Self::clear_dis_slots(ctx);
        }
        Ok(())
    }

    /// `dir == 0`：A->B；`dir == 1`：B->A（luma 顺序互换）。
    ///
    /// 1.0.18：改为 LSFG 式的「时间预测 → 小范围修正 → 中值平滑」三段。
    /// 采样量从 v1 的 ~20096 次/线程降到 ~143 次，约 140 倍（见 interp.hlsl 头部注释）。
    /// v1.1.3 粗到细两层光流（每方向 4 个紧凑 pass，替代旧时间预测 + 窄邻域 + 5x5 盒式模糊）：
    /// 1) cs_flow_coarse：1/4 光流网格 ±6 粗格全搜索（覆盖 ±24 流像素 / 约 ±32~38 全像素）；
    /// 2) cs_flow_smooth：粗流场 3x3 中值（去粗匹配离群，保留运动边界）；
    /// 3) cs_flow_refine：双线性上采样粗流为中心 ±R 全网格 5-tap SAD + 粗流正则 + 抛物线亚像素；
    /// 4) cs_flow_smooth：细流 3x3 中值写 dense[dir]（单位=光流像素），不做 5x5 盒式模糊。
    unsafe fn flow_direction(
        &mut self,
        ctx: &ID3D11DeviceContext,
        dir: usize,
        _first_pair: bool,
        _radius: i32,
    ) -> Result<(), String> {
        // dir=0: A->B（源 luma slot 0 -> 目标 slot 1）；dir=1: B->A（源 slot 1 -> 目标 slot 0）
        let (src, dst) = if dir == 0 { (0usize, 1usize) } else { (1, 0) };
        // v1.1.3 定稿默认参数（无需环境变量即最佳画质）：
        // bm_coarse 读 p3.y (cb[13]) = improv 硬门控阈值（默认 0.003，平坦假位移归零）；
        // bm_refine 只读 p2.z (cb[10]) = prior_w（默认 0.001）与 p2.w (cb[11]) = is_l0；
        // cs_flow_smooth 使用整数 Load + GetDimensions，不读 cb。全方向只更新一次 cb。
        let envf = |k: &str, d: f32| -> f32 { std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d) };
        let mut cb_init = [0.0f32; 20];
        cb_init[10] = envf("RUSTDY_FLOW_PRIOR_W", 0.001); // prior_w (bm_refine 粗流先验正则权重)
        cb_init[11] = 0.0; // p2.w is_l0: L2/L1 = 0（L0 前改为 1.0）
        cb_init[12] = 0.0; // p3.x 保留未用（improv 硬门控不依赖 patch sigma，避免恒真短路）
        cb_init[13] = envf("RUSTDY_FLOW_IMP_TH", 0.003); // p3.y L3 SAD 改善量硬门控阈值
        self.update_cb(ctx, cb_init)?;

        let prof_on = std::env::var("RUSTDY_FLOW_PROF").is_ok();
        let mut gpu_prof: Vec<(String, ID3D11Query, ID3D11Query)> = Vec::new();
        let mut gpu_prof_dj: Option<ID3D11Query> = None;
        if prof_on {
            if let Some(dev) = self.device_from_ctx(ctx) {
                let qd = D3D11_QUERY_DESC { Query: D3D11_QUERY_TIMESTAMP_DISJOINT, MiscFlags: 0 };
                let mut dj: Option<ID3D11Query> = None;
                if dev.CreateQuery(&qd, Some(&mut dj)).is_ok() {
                    if let Some(q) = dj {
                        ctx.Begin(&q);
                        gpu_prof_dj = Some(q);
                    }
                }
            }
        }
        macro_rules! prof_seg {
            ($name:expr, $body:block) => {{
                let qpair: Option<(ID3D11Query, ID3D11Query)> = if prof_on {
                    self.device_from_ctx(ctx).and_then(|dev| {
                        let qd = D3D11_QUERY_DESC { Query: D3D11_QUERY_TIMESTAMP, MiscFlags: 0 };
                        let mut q0: Option<ID3D11Query> = None;
                        let mut q1: Option<ID3D11Query> = None;
                        dev.CreateQuery(&qd, Some(&mut q0)).ok()?;
                        dev.CreateQuery(&qd, Some(&mut q1)).ok()?;
                        let pair = (q0?, q1?);
                        ctx.End(&pair.0);
                        Some(pair)
                    })
                } else { None };
                $body
                if let Some((q0, q1)) = qpair {
                    ctx.End(&q1);
                    gpu_prof.push(($name.to_string(), q0, q1));
                }
            }};
        }

        // 1) L3 宽域粗搜：步长2 [-8,8] 81候选 + 最优±3连续细搜 + 亚像素，improv 硬门控 -> 3x3 中值
        prof_seg!("L3_match", {
            let (lw, lh) = (self.pyr_flow_raw[3].w, self.pyr_flow_raw[3].h);
            ctx.CSSetShader(&self.cs_bm_coarse, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
            ctx.CSSetShaderResources(
                5,
                Some(&[
                    Some(self.pyr_luma[3][src].srv.clone()),
                    Some(self.pyr_luma[3][dst].srv.clone()),
                ]),
            );
            let uavs = [Some(self.pyr_flow_raw[3].uav.clone())];
            ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
            // 16x16 像素块一组，共享块缓存做 81-tap SAD 匹配（块内每组 16x16 线程）
            let (gx, gy) = Self::groups(lw, lh, 16, 16);
            ctx.Dispatch(gx, gy, 1);
            ctx.CSSetShaderResources(5, Some(&[None, None]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);
        });
        prof_seg!("L3_med", {
            self.median_flow(ctx, &self.pyr_flow_raw[3], &self.pyr_flow_med[3])?;
        });

        // 2) L2 / L1 局部引导精搜（曼哈顿菱形 13 候选，K=5，prior_w=0.001）-> 3x3 中值
        for (l, prior_med, tag_m, tag_s) in [
            (2usize, 3usize, "L2_match", "L2_med"),
            (1, 2, "L1_match", "L1_med"),
        ] {
            prof_seg!(tag_m, {
                self.refine_level(ctx, l, src, dst, prior_med)?;
            });
            let raw_srv = self.pyr_flow_raw[l].srv.clone();
            let med_uav = self.pyr_flow_med[l].uav.clone();
            let (lw, lh) = (self.pyr_flow_raw[l].w, self.pyr_flow_raw[l].h);
            prof_seg!(tag_s, {
                self.dispatch_smooth_uav(ctx, &raw_srv, &med_uav, lw, lh)?;
            });
        }

        // 3) L0 局部精搜 -> 3x3 中值直接写 dense[dir]
        cb_init[11] = 1.0; // L0: is_l0 = 1（3x3 9 候选 + 25-tap 亚像素）
        self.update_cb(ctx, cb_init)?;
        prof_seg!("L0_match", {
            self.refine_level(ctx, 0, src, dst, 1)?;
        });
        prof_seg!("L0_med", {
            let raw_srv = self.pyr_flow_raw[0].srv.clone();
            let dst_uav = self.dense[dir].uav.clone();
            let (lw, lh) = (self.flow_w, self.flow_h);
            self.dispatch_smooth_uav(ctx, &raw_srv, &dst_uav, lw, lh)?;
        });

        if prof_on {
            if let Some(dj) = &gpu_prof_dj {
                ctx.End(dj);
            }
            ctx.Flush();
            let mut freq = 0f64;
            let mut disjoint = true;
            if let Some(dj) = &gpu_prof_dj {
                let mut dd = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
                for _ in 0..20000 {
                    let _ = ctx.GetData(dj, Some(&mut dd as *mut _ as *mut c_void), std::mem::size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32, 0);
                    if dd.Frequency != 0 { break; }
                    std::thread::sleep(std::time::Duration::from_micros(20));
                }
                freq = dd.Frequency as f64;
                disjoint = dd.Disjoint.as_bool();
            }
            let mut parts = Vec::new();
            let mut sum = 0.0;
            for (name, q0, q1) in &gpu_prof {
                let mut t0 = 0u64; let mut t1 = 0u64;
                let _ = ctx.GetData(q0, Some(&mut t0 as *mut _ as *mut c_void), 8, 0);
                let _ = ctx.GetData(q1, Some(&mut t1 as *mut _ as *mut c_void), 8, 0);
                let ms = if freq > 0.0 && t1 > t0 { (t1 - t0) as f64 * 1000.0 / freq } else { 0.0 };
                sum += ms;
                parts.push(format!("{}={:.3}", name, ms));
            }
            println!("[gpu-prof] dir={} dj={} sum={:.3}ms {}", dir, disjoint as u8, sum, parts.join(" "));
        }
        Ok(())
    }

    unsafe fn device_from_ctx(&self, ctx: &ID3D11DeviceContext) -> Option<ID3D11Device> {
        ctx.GetDevice().ok()
    }

    unsafe fn refine_level(
        &self,
        ctx: &ID3D11DeviceContext,
        l: usize,
        src: usize,
        dst: usize,
        prior_level: usize,
    ) -> Result<(), String> {
        let (lw, lh) = (self.pyr_flow_raw[l].w, self.pyr_flow_raw[l].h);
        // cb 已在 flow_direction 开头统一设置（p2.z = prior_w = 0.001），这里不再重复 UpdateSubresource
        ctx.CSSetShader(&self.cs_bm_refine, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        ctx.CSSetShaderResources(
            5,
            Some(&[
                Some(self.pyr_luma[l][src].srv.clone()),
                Some(self.pyr_luma[l][dst].srv.clone()),
                Some(self.pyr_flow_med[prior_level].srv.clone()),
            ]),
        );
        let uavs = [Some(self.pyr_flow_raw[l].uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        let (gx, gy) = Self::groups(lw, lh, 16, 16);
        ctx.Dispatch(gx, gy, 1);
        ctx.CSSetShaderResources(5, Some(&[None, None, None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);
        Ok(())
    }

    unsafe fn median_flow(
        &self,
        ctx: &ID3D11DeviceContext,
        input: &GpuTex,
        output: &GpuTex,
    ) -> Result<(), String> {
        self.dispatch_smooth_uav(ctx, &input.srv, &output.uav, input.w, input.h)
    }

    unsafe fn dispatch_smooth_uav(
        &self,
        ctx: &ID3D11DeviceContext,
        srv: &ID3D11ShaderResourceView,
        uav: &ID3D11UnorderedAccessView,
        w: u32,
        h: u32,
    ) -> Result<(), String> {
        // cs_flow_smooth 使用整数 Load + GetDimensions，不读取 cb
        ctx.CSSetShader(&self.cs_smooth, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        ctx.CSSetShaderResources(2, Some(&[Some(srv.clone())]));
        let uavs = [Some(uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        let (gx, gy) = Self::groups(w, h, 8, 8);
        ctx.Dispatch(gx, gy, 1);
        ctx.CSSetShaderResources(2, Some(&[None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);
        Ok(())
    }

    /// v1.0.39：t 落在帧对端点附近（0 或 1）时直接返回 A/B 的 RGBA SRV，跳过一整次光流合成。
    pub fn anchor_srv(&self, t: f32) -> Option<ID3D11ShaderResourceView> {
        // v1.0.51：t=0 端点只取 slot0 的当前真实帧 RGBA，不依赖光流是否就绪。
        // 静止/切镜跳过的一对会走“保持当前帧占满时隙网格”，swap() 后 ready=false，
        // 旧逻辑在这里返回 None → 走到 interp_synthesize 也失败 → 整段静止画面完全不上屏。
        if t <= 0.002 {
            Some(self.rgb[0].srv.clone())
        } else if self.ready && t >= 0.998 {
            Some(self.rgb[1].srv.clone())
        } else {
            None
        }
    }

    /// 合成时刻 `t`（0..1）的中间帧到 `self.dense` 之外的输出纹理，返回其 SRV 供 `draw_stage` 使用。
    ///
    /// `flow_scale_px`：光流像素 -> 全分辨率像素的换算（= 1/flow_scale）。
    /// `max_flow_px`：可信位移上限（全分辨率像素），超出视为不可信。
    pub unsafe fn synthesize(
        &mut self,
        ctx: &ID3D11DeviceContext,
        t: f32,
        flow_scale_px: f32,
        max_flow_px: f32,
    ) -> Result<ID3D11ShaderResourceView, String> {
        if !self.ready {
            return Err("interp flow not ready".into());
        }
        let mut cb = [0.0f32; 20];
        cb[0] = t.clamp(0.0, 1.0);
        cb[1] = flow_scale_px;
        cb[2] = max_flow_px;
        // p0.w（cb[3]）：双向流遮挡平滑开关；false 时 shader 走 v1.0.60 原路径
        cb[3] = if self.occlusion_enabled { 1.0 } else { 0.0 };
        cb[4] = 1.0 / self.full_w as f32;
        cb[5] = 1.0 / self.full_h as f32;
        // p1.zw = 光流 texel 尺寸（blend 中遮挡 mask 5-tap 距离加权用）
        cb[6] = 1.0 / self.flow_w.max(1) as f32;
        cb[7] = 1.0 / self.flow_h.max(1) as f32;
        // v1.1.3 定稿合成参数（cs_blend_q / blend_v3）：
        // p2.x/p2.y = 轨迹一致性终点残差阈值（0..1 亮度域，默认 0.05~0.18 ≈ 13~46/255）；
        // p3.x = 轨迹一致性回退强度 k（HLSL 内 saturate 防负权重，默认 0.90，0 可关闭）；
        // 回退目标是另一路运动补偿后的清晰 warp 颜色，绝不做原位叠化。
        let envf = |k: &str, d: f32| -> f32 { std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d) };
        cb[8] = envf("RUSTDY_SYN_CONS_LO", 0.05);     // p2.x 轨迹残差低阈值
        cb[9] = envf("RUSTDY_SYN_CONS_HI", 0.18);     // p2.y 轨迹残差高阈值
        cb[10] = envf("RUSTDY_SYN_SHARP_POW", 2.5);   // p2.z
        cb[11] = envf("RUSTDY_SYN_WARP_MODE", 0.0);   // p2.w (0=Catmull-Rom, 1=bilinear)
        cb[12] = envf("RUSTDY_SYN_CDIFF_K", 0.90);    // p3.x 轨迹一致性回退强度 k（v1.1.5 配合 Load 端点采样定稿 0.90）
        cb[13] = envf("RUSTDY_SYN_STATIC_LO", 0.03);  // p3.y 静态覆盖层原位/邻域差低阈值
        cb[14] = envf("RUSTDY_SYN_STATIC_HI", 0.10);  // p3.z 静态覆盖层原位/邻域差高阈值
        // p4.x/p4.y（cb[16]/cb[17]）：静态覆盖层的光流端点解释残差阈值（双线性采样，默认 0.06~0.16）
        cb[16] = envf("RUSTDY_SYN_OVL_LO", 0.06);     // p4.x
        cb[17] = envf("RUSTDY_SYN_OVL_HI", 0.16);     // p4.y
        // p3.w（cb[15]）：抗重采样模糊的光滑相位聚拢系数（默认 0.07，0 关闭相位聚拢；clamp 上限 0.15 保证严格单调不折叠）
        cb[15] = envf("RUSTDY_SYN_PHASE_A", 0.07);
        self.update_cb(ctx, cb)?;

        // v1.1.3：全部档位统一使用纯 Catmull-Rom 双向 warp + 局部空间一致性合成核（cs_blend_q），
        // 不再回退到叠化/静态回混路径。着色器内用 GetDimensions 精确换算 flow->full 比例。
        let _ = (flow_scale_px, max_flow_px);
        ctx.CSSetShader(&self.cs_blend_q, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        ctx.CSSetShaderResources(
            8,
            Some(&[
                Some(self.rgb[0].srv.clone()),
                Some(self.rgb[1].srv.clone()),
                Some(self.dense[0].srv.clone()),
                Some(self.dense[1].srv.clone()),
            ]),
        );
        let uavs = [Some(self.out.uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        let (gx, gy) = Self::groups(self.full_w, self.full_h, 8, 8);
        ctx.Dispatch(gx, gy, 1);
        ctx.CSSetShaderResources(8, Some(&[None, None, None, None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);
        self.generated += 1;
        self.jitter_accumulate(ctx, t);
        Ok(self.out.srv.clone())
    }

    /// 每合成一张帧就把抖动统计累加到 GPU 端（不读回、不阻塞）。
    unsafe fn jitter_accumulate(&mut self, ctx: &ID3D11DeviceContext, t: f32) {
        if !self.jitter_init {
            ctx.ClearUnorderedAccessViewUint(&self.jitter_stat.uav, &[0, 0, 0, 0]);
            self.jitter_init = true;
        }
        // 动态步长：把每帧采样数压在 ~13 万以内，保证 1 秒 90 张合成帧的
        // 32 位累加器（abs_sum 最大 255*样本数）不溢出。
        // v1.0.66 保持原口径：抽样网格改变会与周期纹理干涉造成指标混叠，
        // 统计加速改走 shader 组内归约（原子操作 -64x，总和逐位不变）。
        let px = self.full_w as f64 * self.full_h as f64;
        let stride = ((px / 130_000.0).sqrt().ceil() as u32).max(2);
        let flow_to_full = if self.flow_w > 0 {
            self.full_w as f32 / self.flow_w as f32
        } else {
            1.0
        };
        let mut cb = [0.0f32; 20];
        cb[0] = t;
        cb[1] = flow_to_full;
        cb[2] = stride as f32;
        cb[4] = 1.0 / self.full_w.max(1) as f32;
        cb[5] = 1.0 / self.full_h.max(1) as f32;
        if self.update_cb(ctx, cb).is_err() {
            return;
        }

        // 1) 光流场平滑度 & 突变占比（光流分辨率）
        ctx.CSSetShader(&self.cs_jitter_flow, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        ctx.CSSetShaderResources(2, Some(&[Some(self.dense[0].srv.clone())]));
        let uavs = [Some(self.jitter_stat.uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        // v1.0.66：全网格采样不变，shader 内组内归约把原子操作降 64 倍。
        let (fgx, fgy) = Self::groups(self.flow_w, self.flow_h, 8, 8);
        ctx.Dispatch(fgx, fgy, 1);
        ctx.CSSetShaderResources(2, Some(&[None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);

        // 2) 像素域：E_static / static_bad / subtitle_E / ghost / 往返一致性
        cb[0] = t;
        cb[1] = flow_to_full;
        cb[2] = stride as f32;
        cb[4] = 1.0 / self.full_w.max(1) as f32;
        cb[5] = 1.0 / self.full_h.max(1) as f32;
        if self.update_cb(ctx, cb).is_err() {
            return;
        }
        ctx.CSSetShader(&self.cs_jitter, None);
        ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.CSSetSamplers(0, Some(&[Some(self.samp.clone())]));
        ctx.CSSetShaderResources(
            0,
            Some(&[
                Some(self.rgb[0].srv.clone()),
                Some(self.rgb[1].srv.clone()),
                Some(self.dense[0].srv.clone()),
                Some(self.dense[1].srv.clone()),
                Some(self.out.srv.clone()),
            ]),
        );
        let uavs = [Some(self.jitter_stat.uav.clone())];
        ctx.CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
        let nx = self.full_w.div_ceil(stride).max(1);
        let ny = self.full_h.div_ceil(stride).max(1);
        let (gx, gy) = Self::groups(nx, ny, 8, 8);
        ctx.Dispatch(gx, gy, 1);
        ctx.CSSetShaderResources(0, Some(&[None, None, None, None, None]));
        ctx.CSSetUnorderedAccessViews(0, 1, Some([None].as_ptr()), None);
    }

    /// 立即读出并清零当前窗口的统计（测试/验收用；播放路径用 `poll_jitter` 按 1 秒节流）。
    pub unsafe fn read_jitter(
        &mut self,
        ctx: &ID3D11DeviceContext,
    ) -> Result<Option<JitterSample>, String> {
        let src: ID3D11Resource = self.jitter_stat.tex.cast().map_err(|e| e.to_string())?;
        let dst: ID3D11Resource = self.jitter_staging.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst, &src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("jitter Map: {}", e))?;
        let mut a = [0u32; 16];
        unsafe {
            std::ptr::copy_nonoverlapping(m.pData as *const u32, a.as_mut_ptr(), 13);
        }
        ctx.Unmap(&dst, 0);
        ctx.ClearUnorderedAccessViewUint(&self.jitter_stat.uav, &[0, 0, 0, 0]);
        self.jitter_init = true;
        let frames = a[12];
        if frames == 0 {
            return Ok(None);
        }
        let static_n = a[0] as f64;
        let mov_n = a[5] as f64;
        let total_n = (static_n + mov_n).max(1.0);
        let flow_n = a[7].max(1) as f64;
        let sub_n = a[3] as f64;
        Ok(Some(JitterSample {
            e_static: if static_n > 0.0 { a[1] as f32 / static_n as f32 } else { 0.0 },
            static_bad_pct: if static_n > 0.0 { 100.0 * a[2] as f32 / static_n as f32 } else { 0.0 },
            subtitle_e: if sub_n > 0.0 { a[4] as f32 / sub_n as f32 } else { 0.0 },
            ghost_pct: if mov_n > 0.0 { 100.0 * a[6] as f32 / mov_n as f32 } else { 0.0 },
            flow_smooth: a[8] as f32 / 64.0 / flow_n as f32,
            flow_sudden_pct: 100.0 * a[9] as f32 / flow_n as f32,
            fb_err: a[11] as f32 / 16.0 / total_n as f32,
            fb_bad_pct: 100.0 * a[10] as f32 / total_n as f32,
            frames,
        }))
    }

    /// 播放路径：每满 1 秒读回一次窗口统计并清零累加器。
    pub unsafe fn poll_jitter(
        &mut self,
        ctx: &ID3D11DeviceContext,
    ) -> Result<Option<JitterSample>, String> {
        if self.jitter_t0.elapsed().as_secs_f32() < 1.0 {
            return Ok(None);
        }
        self.jitter_t0 = Instant::now();
        self.read_jitter(ctx)
    }

    /// 清空抖动统计与计时窗口（seek / 切视频 / 分辨率变化）。
    pub fn reset_jitter(&mut self, ctx: &ID3D11DeviceContext) {
        // 帧差预检结果属于旧画面对；重置后不得沿用。
        self.diff_pending = false;
        self.last_diff = None;
        self.diff_seq = 0;
        self.diff_done_seq = 0;
        unsafe {
            ctx.ClearUnorderedAccessViewUint(&self.jitter_stat.uav, &[0, 0, 0, 0]);
        }
        self.jitter_init = true;
        self.jitter_t0 = Instant::now();
    }

    /// 交换 A/B（真实帧推进后，B 变成新的 A，省掉一次 NV12->RGBA 转换）。
    pub fn swap(&mut self) {
        self.rgb.swap(0, 1);
        self.luma.swap(0, 1);
        for l in 0..4 {
            self.pyr_luma[l].swap(0, 1);
        }
        self.dense.swap(0, 1);
        self.ready = false;
    }


    pub fn out_size(&self) -> (u32, u32) {
        (self.out.w, self.out.h)
    }

    /// 把合成输出读回 CPU（仅自检/诊断用：staging 拷贝 + Map，正常播放路径不调用）。
    pub unsafe fn read_out_rgba(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
    ) -> Result<Vec<u8>, String> {
        let (w, h) = (self.out.w, self.out.h);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: FULL_FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("interp staging CreateTexture2D: {}", e))?;
        let staging = staging.ok_or("interp staging null")?;
        let src: ID3D11Resource = self.out.tex.cast().map_err(|e| e.to_string())?;
        let dst: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst, &src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("interp Map: {}", e))?;
        let row = (w * 4) as usize;
        let mut out = vec![0u8; row * h as usize];
        for r in 0..h as usize {
            let p = (m.pData as *const u8).add(r * m.RowPitch as usize);
            std::ptr::copy_nonoverlapping(p, out.as_mut_ptr().add(r * row), row);
        }
        ctx.Unmap(&dst, 0);
        Ok(out)
    }

    /// 自检/诊断：读回指定稠密光流场的统计（最小/最大/均值），单位=光流像素。
    pub unsafe fn read_flow_stats(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        dir: usize,
    ) -> Result<(f32, f32, f32, f32), String> {
        self.read_field_stats(device, ctx, &self.dense[dir])
    }

    /// 读回完整光流场（f32 交错 x,y，单位=光流像素；仅自检/诊断用）。
    pub unsafe fn read_flow_field(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        dir: usize,
    ) -> Result<Vec<f32>, String> {
        let tex = &self.dense[dir];
        let (w, h) = (tex.w, tex.h);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: FLOW_FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("flow field staging: {}", e))?;
        let staging = staging.ok_or("flow field staging null")?;
        let src: ID3D11Resource = tex.tex.cast().map_err(|e| e.to_string())?;
        let dst: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst, &src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("flow field Map: {}", e))?;
        let mut out = Vec::with_capacity((w * h * 2) as usize);
        for r in 0..h as usize {
            let row = (m.pData as *const u8).add(r * m.RowPitch as usize) as *const u16;
            for c in 0..w as usize {
                let lo = *row.add(c * 2) as u32;
                let hi = *row.add(c * 2 + 1) as u32;
                out.push(f16_to_f32(lo));
                out.push(f16_to_f32(hi));
            }
        }
        ctx.Unmap(&dst, 0);
        Ok(out)
    }

    /// v1.1.3 诊断：读取光流管线任意中间层（返回 data, w, h, channels）。
    pub unsafe fn debug_read_stage(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        tag: &str,
        dir: usize,
    ) -> Result<(Vec<f32>, u32, u32, usize), String> {
        let tex = match tag {
            "luma" => &self.luma[dir],
            "pyr_luma0" => &self.pyr_luma[0][dir],
            "pyr_luma3" => &self.pyr_luma[3][dir],
            "pyr_flow_raw0" => &self.pyr_flow_raw[0],
            "pyr_flow_raw3" => &self.pyr_flow_raw[3],
            _ => return Err(format!("unknown stage {}", tag)),
        };
        let (w, h) = (tex.w, tex.h);
        let is_luma = tag == "luma" || tag.starts_with("pyr_luma");
        let fmt = if is_luma { LUMA_FMT } else { FLOW_FMT };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("dbg staging: {}", e))?;
        let staging = staging.ok_or("dbg staging null")?;
        let src: ID3D11Resource = tex.tex.cast().map_err(|e| e.to_string())?;
        let dst: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst, &src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("dbg Map: {}", e))?;
        let mut out = Vec::with_capacity((w * h * if is_luma { 1 } else { 2 }) as usize);
        for r in 0..h as usize {
            let row = (m.pData as *const u8).add(r * m.RowPitch as usize);
            if is_luma {
                for c in 0..w as usize {
                    out.push(*row.add(c) as f32 / 255.0);
                }
            } else {
                let r16 = row as *const u16;
                for c in 0..w as usize {
                    out.push(f16_to_f32(*r16.add(c * 2) as u32));
                    out.push(f16_to_f32(*r16.add(c * 2 + 1) as u32));
                }
            }
        }
        ctx.Unmap(&dst, 0);
        Ok((out, w, h, if is_luma { 1 } else { 2 }))
    }

    /// 读 pred 场统计（诊断 predict 阶段）。
    pub unsafe fn read_pred_stats(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        dir: usize,
    ) -> Result<(f32, f32, f32, f32), String> {
        self.read_field_stats(device, ctx, &self.pred[dir])
    }

    unsafe fn read_field_stats(
        &self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        tex: &GpuTex,
    ) -> Result<(f32, f32, f32, f32), String> {
        let (w, h) = (tex.w, tex.h);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: FLOW_FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("flow staging: {}", e))?;
        let staging = staging.ok_or("flow staging null")?;
        let src: ID3D11Resource = tex.tex.cast().map_err(|e| e.to_string())?;
        let dst: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst, &src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("flow Map: {}", e))?;
        let mut mnx = f32::MAX;
        let mut mxx = f32::MIN;
        let mut mny = f32::MAX;
        let mut mxy = f32::MIN;
        let mut sx = 0f64;
        let mut sy = 0f64;
        let mut n = 0f64;
        for r in 0..h as usize {
            let row = (m.pData as *const u8).add(r * m.RowPitch as usize) as *const u16;
            for c in 0..w as usize {
                let lo = *row.add(c * 2) as u32;
                let hi = *row.add(c * 2 + 1) as u32;
                let fx = f16_to_f32(lo);
                let fy = f16_to_f32(hi);
                mnx = mnx.min(fx);
                mxx = mxx.max(fx);
                mny = mny.min(fy);
                mxy = mxy.max(fy);
                sx += fx as f64;
                sy += fy as f64;
                n += 1.0;
            }
        }
        ctx.Unmap(&dst, 0);
        let _ = (mny, mxy);
        Ok((mnx, mxx, (sx / n.max(1.0)) as f32, (sy / n.max(1.0)) as f32))
    }

}

/// IEEE-754 half → f32（R16G16_FLOAT 读回用）。
fn f16_to_f32(h: u32) -> f32 {
    let sign = (h >> 15) & 1;
    let exp = (h >> 10) & 0x1f;
    let mant = h & 0x3ff;
    let v = if exp == 0 {
        if mant == 0 {
            0.0
        } else {
            (mant as f32) * 2f32.powi(-24)
        }
    } else if exp == 0x1f {
        if mant == 0 { f32::INFINITY } else { f32::NAN }
    } else {
        (1.0 + mant as f32 / 1024.0) * 2f32.powi(exp as i32 - 15)
    };
    if sign == 1 { -v } else { v }
}

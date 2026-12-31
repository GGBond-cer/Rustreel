#![allow(dead_code, non_snake_case, non_camel_case_types)]
//! Dynamic binding to the official FFmpeg LGPL shared runtime (pinned BtbN build).
//!
//! Pinned release (see scripts/fetch-ffmpeg.ps1 for URL + SHA256):
//!   BtbN/FFmpeg-Builds autobuild-2026-12-21-12-44
//!   ffmpeg-n8.1.4-43-gfc652537fd-win64-lgpl-shared-8.1.zip
//!   avcodec 62.28.104 / avformat 62.12.104 / avutil 60.26.104
//!
//! Struct layouts below are transcribed field-by-field from the *official public headers*
//! shipped in that exact zip (include/libavcodec, libavformat, libavutil). No reverse-engineered
//! offsets: every access goes through these `#[repr(C)]` definitions, and `verify_pinned`
//! refuses to run against any DLL whose library versions differ from the pinned build
//! (wrong-version DLLs would move fields and silently corrupt memory).
//!
//! Loading: runtime `LoadLibraryExW` (absolute path, DLL-load-dir + System32 search only)
//! + `GetProcAddress`. No import-table linkage: a missing/corrupt DLL produces an explicit
//! error at startup instead of a loader crash or a silent black screen.
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CString};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

pub type Vp = *mut c_void;

extern "system" {
    fn LoadLibraryExW(lpLibFileName: *const u16, hFile: Vp, dwFlags: u32) -> Vp;
    fn GetProcAddress(hModule: Vp, lpProcName: *const u8) -> Vp;
}

// ---------------------------------------------------------------- pinned versions
/// av_version_info() of the pinned BtbN build (git describe of the 8.1 branch snapshot).
pub const EXPECTED_VERSION_INFO: &str = "n8.1.4-43-gfc652537fd-20261221";
pub const EXPECTED_AVCODEC_VERSION: c_uint = (62 << 16) | (28 << 8) | 104;
pub const EXPECTED_AVFORMAT_VERSION: c_uint = (62 << 16) | (12 << 8) | 104;
pub const EXPECTED_AVUTIL_VERSION: c_uint = (60 << 16) | (26 << 8) | 104;
/// Exit code when the FFmpeg runtime is missing / wrong-version (kept distinct from 1).
pub const EXIT_FFMPEG_RUNTIME: i32 = 3;

pub const DLL_AVUTIL: &str = "avutil-60.dll";
pub const DLL_AVCODEC: &str = "avcodec-62.dll";
pub const DLL_AVFORMAT: &str = "avformat-62.dll";
/// avcodec links swresample internally (FFmpeg >= 5.x); we never call it (WASAPI does
/// rate conversion), but the DLL must be present for avcodec to load.
pub const DLL_SWRESAMPLE: &str = "swresample-6.dll";

// ---------------------------------------------------------------- constants
pub const AV_NUM_DATA_POINTERS: usize = 8;
pub const AVERROR_AGAIN: i32 = -11;
pub const AVERROR_EIO: i32 = -5;
pub const AVERROR_EOF: i32 = -541478725;
pub const AV_PIX_FMT_NONE: i32 = -1;
/// D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE
pub const D3D11_BIND_DECODER_SR: u32 = 0x208;

// Pixel-format / hw-device ids are resolved by name at load time (av_get_pix_fmt /
// av_hwdevice_find_type_by_name) instead of hard-coding enum values.
static PIX_NV12: AtomicI32 = AtomicI32::new(-1);
static PIX_P010: AtomicI32 = AtomicI32::new(-1);
static PIX_D3D11: AtomicI32 = AtomicI32::new(-1);
static HWDEV_D3D11VA: AtomicI32 = AtomicI32::new(-1);

pub fn pix_nv12() -> i32 { PIX_NV12.load(Ordering::Relaxed) }
pub fn pix_p010() -> i32 { PIX_P010.load(Ordering::Relaxed) }
pub fn pix_d3d11() -> i32 { PIX_D3D11.load(Ordering::Relaxed) }
pub fn hwdev_d3d11va() -> i32 { HWDEV_D3D11VA.load(Ordering::Relaxed) }

// ---------------------------------------------------------------- structs (official headers)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AVRational {
    pub num: c_int,
    pub den: c_int,
}

/// AVBuffer is opaque to us; only AVBufferRef is public API.
#[repr(C)]
pub struct AVBufferRef {
    pub buffer: Vp,
    pub data: *mut u8,
    pub size: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AVChannelLayoutU {
    pub mask: u64,
    pub map: Vp,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AVChannelLayout {
    pub order: c_int,
    pub nb_channels: c_int,
    pub u: AVChannelLayoutU,
    pub opaque: Vp,
}

#[repr(C)]
pub struct AVFrame {
    pub data: [*mut u8; AV_NUM_DATA_POINTERS],
    pub linesize: [c_int; AV_NUM_DATA_POINTERS],
    pub extended_data: *mut *mut u8,
    pub width: c_int,
    pub height: c_int,
    pub nb_samples: c_int,
    pub format: c_int,
    pub pict_type: c_int,
    pub sample_aspect_ratio: AVRational,
    pub pts: i64,
    pub pkt_dts: i64,
    pub time_base: AVRational,
    pub quality: c_int,
    pub opaque: Vp,
    pub repeat_pict: c_int,
    pub sample_rate: c_int,
    pub buf: [*mut AVBufferRef; AV_NUM_DATA_POINTERS],
    pub extended_buf: *mut *mut AVBufferRef,
    pub nb_extended_buf: c_int,
    pub side_data: Vp,
    pub nb_side_data: c_int,
    pub flags: c_int,
    pub color_range: c_int,
    pub color_primaries: c_int,
    pub color_trc: c_int,
    pub colorspace: c_int,
    pub chroma_location: c_int,
    pub best_effort_timestamp: i64,
    pub metadata: Vp,
    pub decode_error_flags: c_int,
    pub hw_frames_ctx: *mut AVBufferRef,
    pub opaque_ref: *mut AVBufferRef,
    pub crop_top: usize,
    pub crop_bottom: usize,
    pub crop_left: usize,
    pub crop_right: usize,
    pub private_ref: Vp,
    pub ch_layout: AVChannelLayout,
    pub duration: i64,
    pub alpha_mode: c_int,
}

#[repr(C)]
pub struct AVPacket {
    pub buf: *mut AVBufferRef,
    pub pts: i64,
    pub dts: i64,
    pub data: *mut u8,
    pub size: c_int,
    pub stream_index: c_int,
    pub flags: c_int,
    pub side_data: Vp,
    pub side_data_elems: c_int,
    pub duration: i64,
    pub pos: i64,
    pub opaque: Vp,
    pub opaque_ref: *mut AVBufferRef,
    pub time_base: AVRational,
}

#[repr(C)]
pub struct AVCodecParameters {
    pub codec_type: c_int,
    pub codec_id: c_int,
    pub codec_tag: u32,
    pub extradata: *mut u8,
    pub extradata_size: c_int,
    pub coded_side_data: Vp,
    pub nb_coded_side_data: c_int,
    pub format: c_int,
    pub bit_rate: i64,
    pub bits_per_coded_sample: c_int,
    pub bits_per_raw_sample: c_int,
    pub profile: c_int,
    pub level: c_int,
    pub width: c_int,
    pub height: c_int,
    pub sample_aspect_ratio: AVRational,
    pub framerate: AVRational,
    pub field_order: c_int,
    pub color_range: c_int,
    pub color_primaries: c_int,
    pub color_trc: c_int,
    pub color_space: c_int,
    pub chroma_location: c_int,
    pub video_delay: c_int,
    pub ch_layout: AVChannelLayout,
    pub sample_rate: c_int,
    pub block_align: c_int,
    pub frame_size: c_int,
    pub initial_padding: c_int,
    pub trailing_padding: c_int,
    pub seek_preroll: c_int,
    pub alpha_mode: c_int,
}

#[repr(C)]
pub struct AVStream {
    pub av_class: Vp,
    pub index: c_int,
    pub id: c_int,
    pub codecpar: *mut AVCodecParameters,
    pub priv_data: Vp,
    pub time_base: AVRational,
    pub start_time: i64,
    pub duration: i64,
    pub nb_frames: i64,
    pub disposition: c_int,
    pub discard: c_int,
    pub sample_aspect_ratio: AVRational,
    pub metadata: Vp,
    pub avg_frame_rate: AVRational,
    pub attached_pic: AVPacket,
    pub event_flags: c_int,
    pub r_frame_rate: AVRational,
    pub pts_wrap_bits: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AVIOInterruptCB {
    pub callback: Vp,
    pub opaque: Vp,
}

pub type AvLogCallback = unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *mut c_void);

#[repr(C)]
pub struct AvioDiagView {
    pub av_class: Vp,
    pub buffer: *mut u8,
    pub buffer_size: c_int,
    pub buf_ptr: *mut u8,
    pub buf_end: *mut u8,
    pub opaque: Vp,
    pub read_packet: Vp,
    pub write_packet: Vp,
    pub seek: Vp,
    pub pos: i64,
    pub eof_reached: c_int,
    pub error: c_int,
    pub write_flag: c_int,
    pub max_packet_size: c_int,
    pub min_packet_size: c_int,
    pub checksum: c_ulong,
    pub checksum_ptr: *mut u8,
    pub update_checksum: Vp,
    pub read_pause: Vp,
    pub read_seek: Vp,
    pub seekable: c_int,
    pub direct: c_int,
    pub protocol_whitelist: *const c_char,
    pub protocol_blacklist: *const c_char,
    pub write_data_type: Vp,
    pub ignore_boundary_point: c_int,
    pub buf_ptr_max: *mut u8,
    pub bytes_read: i64,
    pub bytes_written: i64,
}

#[repr(C)]
pub struct FfioDiagTail {
    pub short_seek_get: Vp,
    pub short_seek_threshold: c_int,
    pub current_type: c_int,
    pub last_time: i64,
    pub maxsize: i64,
    pub bytes_read: i64,
    pub bytes_written: i64,
    pub seek_count: c_int,
    pub writeout_count: c_int,
    pub orig_buffer_size: c_int,
    pub written_output_size: i64,
}

#[repr(C)]
pub struct AVFormatContext {
    pub av_class: Vp,
    pub iformat: Vp,
    pub oformat: Vp,
    pub priv_data: Vp,
    pub pb: Vp,
    pub ctx_flags: c_int,
    pub nb_streams: c_uint,
    pub streams: *mut *mut AVStream,
    pub nb_stream_groups: c_uint,
    pub stream_groups: Vp,
    pub nb_chapters: c_uint,
    pub chapters: Vp,
    pub url: *mut c_char,
    pub start_time: i64,
    pub duration: i64,
    pub bit_rate: i64,
    pub packet_size: c_uint,
    pub max_delay: c_int,
    pub flags: c_int,
    pub probesize: i64,
    pub max_analyze_duration: i64,
    pub key: *const u8,
    pub keylen: c_int,
    pub nb_programs: c_uint,
    pub programs: Vp,
    pub video_codec_id: c_int,
    pub audio_codec_id: c_int,
    pub subtitle_codec_id: c_int,
    pub data_codec_id: c_int,
    pub metadata: Vp,
    pub start_time_realtime: i64,
    pub fps_probe_size: c_int,
    pub error_recognition: c_int,
    pub interrupt_callback: AVIOInterruptCB,
    pub debug: c_int,
    pub max_streams: c_int,
    pub max_index_size: c_uint,
    pub max_picture_buffer: c_uint,
    pub max_interleave_delta: i64,
    pub max_ts_probe: c_int,
    pub max_chunk_duration: c_int,
    pub max_chunk_size: c_int,
    pub max_probe_packets: c_int,
    pub strict_std_compliance: c_int,
    pub event_flags: c_int,
    pub avoid_negative_ts: c_int,
    pub audio_preload: c_int,
    pub use_wallclock_as_timestamps: c_int,
    pub skip_estimate_duration_from_pts: c_int,
    pub avio_flags: c_int,
    pub duration_estimation_method: c_int,
    pub skip_initial_bytes: i64,
    pub correct_ts_overflow: c_uint,
    pub seek2any: c_int,
    pub flush_packets: c_int,
    pub probe_score: c_int,
    pub format_probesize: c_int,
    pub codec_whitelist: *mut c_char,
    pub format_whitelist: *mut c_char,
    pub protocol_whitelist: *mut c_char,
    pub protocol_blacklist: *mut c_char,
    pub io_repositioned: c_int,
    pub video_codec: Vp,
    pub audio_codec: Vp,
    pub subtitle_codec: Vp,
    pub data_codec: Vp,
    pub metadata_header_padding: c_int,
    pub opaque: Vp,
    pub control_message_cb: Vp,
    pub output_ts_offset: i64,
    pub dump_separator: *mut u8,
    pub io_open: Vp,
    pub io_close2: Vp,
    pub duration_probesize: i64,
    pub name: *mut c_char,
}

/// Callback type of AVCodecContext.get_format (the only callback we install).
pub type GetFormatFn = unsafe extern "C" fn(*mut AVCodecContext, *const c_int) -> c_int;

#[repr(C)]
pub struct AVCodecContext {
    pub av_class: Vp,
    pub log_level_offset: c_int,
    pub codec_type: c_int,
    pub codec: Vp,
    pub codec_id: c_int,
    pub codec_tag: c_uint,
    pub priv_data: Vp,
    pub internal: Vp,
    pub opaque: Vp,
    pub bit_rate: i64,
    pub flags: c_int,
    pub flags2: c_int,
    pub extradata: *mut u8,
    pub extradata_size: c_int,
    pub time_base: AVRational,
    pub pkt_timebase: AVRational,
    pub framerate: AVRational,
    pub delay: c_int,
    pub width: c_int,
    pub height: c_int,
    pub coded_width: c_int,
    pub coded_height: c_int,
    pub sample_aspect_ratio: AVRational,
    pub pix_fmt: c_int,
    pub sw_pix_fmt: c_int,
    pub color_primaries: c_int,
    pub color_trc: c_int,
    pub colorspace: c_int,
    pub color_range: c_int,
    pub chroma_sample_location: c_int,
    pub field_order: c_int,
    pub refs: c_int,
    pub has_b_frames: c_int,
    pub slice_flags: c_int,
    pub draw_horiz_band: Vp,
    pub get_format: Option<GetFormatFn>,
    pub max_b_frames: c_int,
    pub b_quant_factor: f32,
    pub b_quant_offset: f32,
    pub i_quant_factor: f32,
    pub i_quant_offset: f32,
    pub lumi_masking: f32,
    pub temporal_cplx_masking: f32,
    pub spatial_cplx_masking: f32,
    pub p_masking: f32,
    pub dark_masking: f32,
    pub nsse_weight: c_int,
    pub me_cmp: c_int,
    pub me_sub_cmp: c_int,
    pub mb_cmp: c_int,
    pub ildct_cmp: c_int,
    pub dia_size: c_int,
    pub last_predictor_count: c_int,
    pub me_pre_cmp: c_int,
    pub pre_dia_size: c_int,
    pub me_subpel_quality: c_int,
    pub me_range: c_int,
    pub mb_decision: c_int,
    pub intra_matrix: *mut u16,
    pub inter_matrix: *mut u16,
    pub chroma_intra_matrix: *mut u16,
    // FF_API_INTRA_DC_PRECISION = (LIBAVCODEC_VERSION_MAJOR < 63) -> present in 62.x
    pub intra_dc_precision: c_int,
    pub mb_lmin: c_int,
    pub mb_lmax: c_int,
    pub bidir_refine: c_int,
    pub keyint_min: c_int,
    pub gop_size: c_int,
    pub mv0_threshold: c_int,
    pub slices: c_int,
    pub sample_rate: c_int,
    pub sample_fmt: c_int,
    pub ch_layout: AVChannelLayout,
    pub frame_size: c_int,
    pub block_align: c_int,
    pub cutoff: c_int,
    pub audio_service_type: c_int,
    pub request_sample_fmt: c_int,
    pub initial_padding: c_int,
    pub trailing_padding: c_int,
    pub seek_preroll: c_int,
    pub get_buffer2: Vp,
    pub bit_rate_tolerance: c_int,
    pub global_quality: c_int,
    pub compression_level: c_int,
    pub qcompress: f32,
    pub qblur: f32,
    pub qmin: c_int,
    pub qmax: c_int,
    pub max_qdiff: c_int,
    pub rc_buffer_size: c_int,
    pub rc_override_count: c_int,
    pub rc_override: Vp,
    pub rc_max_rate: i64,
    pub rc_min_rate: i64,
    pub rc_max_available_vbv_use: f32,
    pub rc_min_vbv_overflow_use: f32,
    pub rc_initial_buffer_occupancy: c_int,
    pub trellis: c_int,
    pub stats_out: *mut c_char,
    pub stats_in: *mut c_char,
    pub workaround_bugs: c_int,
    pub strict_std_compliance: c_int,
    pub error_concealment: c_int,
    pub debug: c_int,
    pub err_recognition: c_int,
    pub hwaccel: Vp,
    pub hwaccel_context: Vp,
    pub hw_frames_ctx: *mut AVBufferRef,
    pub hw_device_ctx: *mut AVBufferRef,
    pub hwaccel_flags: c_int,
    pub extra_hw_frames: c_int,
    pub error: [u64; AV_NUM_DATA_POINTERS],
    pub dct_algo: c_int,
    pub idct_algo: c_int,
    pub bits_per_coded_sample: c_int,
    pub bits_per_raw_sample: c_int,
    pub thread_count: c_int,
    pub thread_type: c_int,
    pub active_thread_type: c_int,
    pub execute: Vp,
    pub execute2: Vp,
    pub profile: c_int,
    pub level: c_int,
    // FF_API_CODEC_PROPS = (LIBAVCODEC_VERSION_MAJOR < 63) -> present in 62.x
    pub properties: c_uint,
    pub skip_loop_filter: c_int,
    pub skip_idct: c_int,
    pub skip_frame: c_int,
    pub skip_alpha: c_int,
    pub skip_top: c_int,
    pub skip_bottom: c_int,
    pub lowres: c_int,
    pub codec_descriptor: Vp,
    pub sub_charenc: *mut c_char,
    pub sub_charenc_mode: c_int,
    pub subtitle_header_size: c_int,
    pub subtitle_header: *mut u8,
    pub dump_separator: *mut u8,
    pub codec_whitelist: *mut c_char,
    pub coded_side_data: Vp,
    pub nb_coded_side_data: c_int,
    pub export_side_data: c_int,
    pub max_pixels: i64,
    pub apply_cropping: c_int,
    pub discard_damaged_percentage: c_int,
    pub max_samples: i64,
    pub get_encode_buffer: Vp,
    pub frame_num: i64,
    pub side_data_prefer_packet: *mut c_int,
    pub nb_side_data_prefer_packet: c_uint,
    pub decoded_side_data: Vp,
    pub nb_decoded_side_data: c_int,
    pub alpha_mode: c_int,
}

#[repr(C)]
pub struct AVHWDeviceContext {
    pub av_class: Vp,
    pub type_: c_int,
    pub hwctx: Vp,
    pub free: Vp,
    pub user_opaque: Vp,
}

#[repr(C)]
pub struct AVHWFramesContext {
    pub av_class: Vp,
    pub device_ref: *mut AVBufferRef,
    pub device_ctx: *mut AVHWDeviceContext,
    pub hwctx: Vp,
    pub free: Vp,
    pub user_opaque: Vp,
    pub pool: Vp,
    pub initial_pool_size: c_int,
    pub format: c_int,
    pub sw_format: c_int,
    pub width: c_int,
    pub height: c_int,
}

#[repr(C)]
pub struct AVD3D11VADeviceContext {
    pub device: Vp,
    pub device_context: Vp,
    pub video_device: Vp,
    pub video_context: Vp,
    pub lock: Vp,
    pub unlock: Vp,
    pub lock_ctx: Vp,
    pub BindFlags: u32,
    pub MiscFlags: u32,
}

#[repr(C)]
pub struct AVD3D11VAFramesContext {
    pub texture: Vp,
    pub BindFlags: u32,
    pub MiscFlags: u32,
    pub texture_infos: Vp,
}

#[repr(C)]
pub struct AVCodecHWConfig {
    pub pix_fmt: c_int,
    pub methods: c_int,
    pub device_type: c_int,
}

/// AVClass prefix: only class_name (offset 0) is read, by the layout selftest.
#[repr(C)]
pub struct AVClass {
    pub class_name: *const c_char,
}

// ---------------------------------------------------------------- typed casts
#[inline]
pub unsafe fn fmt_ctx<'a>(p: Vp) -> &'a AVFormatContext { &*(p as *const AVFormatContext) }
#[inline]
pub unsafe fn fmt_ctx_mut<'a>(p: Vp) -> &'a mut AVFormatContext { &mut *(p as *mut AVFormatContext) }
#[inline]
pub unsafe fn stream<'a>(p: Vp) -> &'a AVStream { &*(p as *const AVStream) }
#[inline]
pub unsafe fn codecpar<'a>(p: Vp) -> &'a AVCodecParameters { &*(p as *const AVCodecParameters) }
#[inline]
pub unsafe fn frame<'a>(p: Vp) -> &'a AVFrame { &*(p as *const AVFrame) }
#[inline]
pub unsafe fn packet<'a>(p: Vp) -> &'a AVPacket { &*(p as *const AVPacket) }
#[inline]
pub unsafe fn codec_ctx<'a>(p: Vp) -> &'a AVCodecContext { &*(p as *const AVCodecContext) }
#[inline]
pub unsafe fn codec_ctx_mut<'a>(p: Vp) -> &'a mut AVCodecContext { &mut *(p as *mut AVCodecContext) }
#[inline]
pub unsafe fn buffer_ref<'a>(p: Vp) -> &'a AVBufferRef { &*(p as *const AVBufferRef) }
#[inline]
pub unsafe fn hwdevice_ctx<'a>(p: Vp) -> &'a AVHWDeviceContext { &*(p as *const AVHWDeviceContext) }
#[inline]
pub unsafe fn hwframes_ctx_mut<'a>(p: Vp) -> &'a mut AVHWFramesContext { &mut *(p as *mut AVHWFramesContext) }

pub unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
}

/// AVClass.class_name of any object whose first field is `const AVClass *av_class`.
pub unsafe fn av_class_name(obj: Vp) -> String {
    let cls = *(obj as *const Vp) as *const AVClass;
    if cls.is_null() {
        return String::new();
    }
    cstr((*cls).class_name)
}

// ---------------------------------------------------------------- get_format
pub static GET_FORMAT_HW: AtomicBool = AtomicBool::new(false);
/// av_buffer_ref fn ptr, used from the get_format callback.
pub static GF_BUFREF: std::sync::atomic::AtomicPtr<c_void> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Per-AVCodecContext hw_frames_ctx registry (1.0.28): ff_get_format() unrefs
/// avctx->hw_frames_ctx before calling get_format, so the callback injects this
/// session's own frames pool by ctx pointer. A process-wide slot would let concurrent
/// prefetch/racing sessions share one pool (sporadic corruption).
static HW_FRAMES_BY_CTX: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<usize, usize>>> =
    std::sync::OnceLock::new();

pub fn register_hw_frames(ctx: Vp, frames: Vp) {
    if let Ok(mut g) = HW_FRAMES_BY_CTX
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
    {
        g.insert(ctx as usize, frames as usize);
    }
}

pub fn unregister_hw_frames(ctx: Vp) {
    if let Some(m) = HW_FRAMES_BY_CTX.get() {
        if let Ok(mut g) = m.lock() {
            g.remove(&(ctx as usize));
        }
    }
}

/// get_format callback.
/// Hardware mode (GET_FORMAT_HW=true, all playback paths): accept ONLY AV_PIX_FMT_D3D11
/// and inject this context's own hw_frames_ctx. If the decoder offers no D3D11 (e.g. AV1
/// on a GPU without AV1 hardware decode), return AV_PIX_FMT_NONE so open/decode fails
/// explicitly — never silently fall back to CPU software decode (dav1d etc.).
/// Diagnostic mode (GET_FORMAT_HW=false, offline selftests only): accept the first
/// offered format (software), which is never used by the player shell.
pub unsafe extern "C" fn get_format_cb(ctx: *mut AVCodecContext, fmt: *const c_int) -> c_int {
    let d3d11 = pix_d3d11();
    let hw = GET_FORMAT_HW.load(Ordering::Relaxed);
    let mut p = fmt;
    let mut first = -1;
    while *p != -1 {
        if first < 0 {
            first = *p;
        }
        if hw && *p == d3d11 {
            if (*ctx).hw_frames_ctx.is_null() {
                let fr = match HW_FRAMES_BY_CTX.get().and_then(|m| m.lock().ok()) {
                    Some(g) => g.get(&(ctx as usize)).copied().unwrap_or(0) as Vp,
                    None => std::ptr::null_mut(),
                };
                let bf = GF_BUFREF.load(Ordering::Relaxed);
                if !fr.is_null() && !bf.is_null() {
                    let f: unsafe extern "C" fn(Vp) -> Vp = std::mem::transmute(bf);
                    (*ctx).hw_frames_ctx = f(fr) as *mut AVBufferRef;
                }
            }
            return d3d11;
        }
        p = p.add(1);
    }
    if hw {
        return AV_PIX_FMT_NONE; // strict hw-only: explicit failure, no silent sw decode
    }
    first
}

// ---------------------------------------------------------------- dynamic loading
pub struct Ffi {
    pub lib: Vp,
    pub lib_avutil: Vp,
    pub lib_avcodec: Vp,
    pub avformat_network_init: unsafe extern "C" fn() -> c_int,
    pub avformat_open_input: unsafe extern "C" fn(*mut Vp, *const c_char, Vp, *mut Vp) -> c_int,
    pub avformat_find_stream_info: unsafe extern "C" fn(Vp, Vp) -> c_int,
    pub avformat_close_input: unsafe extern "C" fn(*mut Vp),
    pub av_read_frame: unsafe extern "C" fn(Vp, Vp) -> c_int,
    pub av_seek_frame: unsafe extern "C" fn(Vp, c_int, i64, c_int) -> c_int,
    pub av_packet_alloc: unsafe extern "C" fn() -> Vp,
    pub av_packet_free: unsafe extern "C" fn(*mut Vp),
    pub av_packet_unref: unsafe extern "C" fn(Vp),
    pub av_find_best_stream: unsafe extern "C" fn(Vp, c_int, c_int, c_int, *mut Vp, c_int) -> c_int,
    pub avcodec_find_decoder: unsafe extern "C" fn(c_int) -> Vp,
    pub avcodec_find_decoder_by_name: unsafe extern "C" fn(*const c_char) -> Vp,
    pub avcodec_alloc_context3: unsafe extern "C" fn(Vp) -> Vp,
    pub avcodec_parameters_to_context: unsafe extern "C" fn(Vp, Vp) -> c_int,
    pub avcodec_open2: unsafe extern "C" fn(Vp, Vp, *mut Vp) -> c_int,
    pub avcodec_send_packet: unsafe extern "C" fn(Vp, Vp) -> c_int,
    pub avcodec_receive_frame: unsafe extern "C" fn(Vp, Vp) -> c_int,
    pub avcodec_flush_buffers: unsafe extern "C" fn(Vp),
    pub avcodec_free_context: unsafe extern "C" fn(*mut Vp),
    pub avcodec_get_name: unsafe extern "C" fn(c_int) -> *const c_char,
    pub avcodec_get_hw_config: unsafe extern "C" fn(Vp, c_int) -> Vp,
    pub avcodec_iterate: unsafe extern "C" fn(*mut Vp) -> Vp,
    pub av_hwdevice_ctx_create: unsafe extern "C" fn(*mut Vp, c_int, *const c_char, Vp, c_int) -> c_int,
    pub av_hwdevice_ctx_alloc: unsafe extern "C" fn(c_int) -> Vp,
    pub av_hwdevice_ctx_init: unsafe extern "C" fn(Vp) -> c_int,
    pub av_hwdevice_iterate_types: unsafe extern "C" fn(c_int) -> c_int,
    pub av_hwdevice_find_type_by_name: unsafe extern "C" fn(*const c_char) -> c_int,
    pub av_hwframe_ctx_alloc: unsafe extern "C" fn(Vp) -> Vp,
    pub av_hwframe_ctx_init: unsafe extern "C" fn(Vp) -> c_int,
    pub av_buffer_ref: unsafe extern "C" fn(Vp) -> Vp,
    pub av_buffer_unref: unsafe extern "C" fn(*mut Vp),
    pub av_frame_alloc: unsafe extern "C" fn() -> Vp,
    pub av_frame_free: unsafe extern "C" fn(*mut Vp),
    pub av_frame_unref: unsafe extern "C" fn(Vp),
    pub av_strerror: unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int,
    pub av_log_set_level: unsafe extern "C" fn(c_int),
    pub av_log_set_callback: unsafe extern "C" fn(Option<AvLogCallback>),
    pub av_log_format_line2: unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *mut c_void, *mut c_char, c_int, *mut c_int) -> c_int,
    pub av_log_default_callback: unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *mut c_void),
    pub avio_size: unsafe extern "C" fn(Vp) -> i64,
    pub avio_enum_protocols: unsafe extern "C" fn(*mut Vp, c_int) -> *const c_char,
    pub av_demuxer_iterate: unsafe extern "C" fn(*mut Vp) -> Vp,
    pub av_version_info: unsafe extern "C" fn() -> *const c_char,
    pub avcodec_version: unsafe extern "C" fn() -> c_uint,
    pub avformat_version: unsafe extern "C" fn() -> c_uint,
    pub avutil_version: unsafe extern "C" fn() -> c_uint,
    pub avformat_alloc_context: unsafe extern "C" fn() -> Vp,
    pub avformat_free_context: unsafe extern "C" fn(Vp),
    pub av_dict_set: unsafe extern "C" fn(*mut Vp, *const c_char, *const c_char, c_int) -> c_int,
    pub av_dict_free: unsafe extern "C" fn(*mut Vp),
    pub av_get_pix_fmt: unsafe extern "C" fn(*const c_char) -> c_int,
    pub av_get_pix_fmt_name: unsafe extern "C" fn(c_int) -> *const c_char,
    pub av_hwframe_transfer_data: unsafe extern "C" fn(Vp, Vp, c_int) -> c_int,
    pub av_hwdevice_get_hwframe_constraints: Option<unsafe extern "C" fn(Vp, Vp) -> Vp>,
    pub av_hwframe_constraints_free: Option<unsafe extern "C" fn(*mut Vp)>,
}

unsafe fn sym<T: Copy>(lib: Vp, name: &str) -> Result<T, String> {
    let c = CString::new(name).unwrap();
    let p = GetProcAddress(lib, c.as_ptr() as *const u8);
    if p.is_null() {
        return Err(format!("missing export: {}", name));
    }
    Ok(std::mem::transmute_copy(&p))
}

/// Optional export: returns None instead of failing the whole DLL load.
unsafe fn sym_opt<T: Copy>(lib: Vp, name: &str) -> Option<T> {
    let c = CString::new(name).unwrap();
    let p = GetProcAddress(lib, c.as_ptr() as *const u8);
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&p))
    }
}

/// Default runtime directory: the directory of the running exe (absolute-path loading,
/// anti-hijacking). No probing of any external/official-client directory.
pub fn default_runtime_dir() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()))
        .unwrap_or_else(|| ".".to_string())
}

impl Ffi {
    /// Load the pinned FFmpeg runtime (avutil/avcodec/avformat) from `dir`.
    /// Absolute paths + LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32:
    /// dependent DLLs resolve only from the runtime dir and System32, never CWD/PATH.
    pub unsafe fn load(dir: &str) -> Result<Ffi, String> {
        let load_one = |name: &str| -> Result<Vp, String> {
            let joined = std::path::Path::new(dir).join(name);
            let full = joined.canonicalize().unwrap_or(joined);
            let w: Vec<u16> = full.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
            const FLAGS: u32 = 0x100 /* DLL_LOAD_DIR */ | 0x800 /* SYSTEM32 */;
            let lib = LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), FLAGS);
            if lib.is_null() {
                return Err(format!(
                    "FFmpeg 运行库缺失或损坏：{}（错误 {}）。请运行 scripts/fetch-ffmpeg.ps1 获取钉版 DLL 并放到 exe 同目录。",
                    full.display(),
                    std::io::Error::last_os_error()
                ));
            }
            Ok(lib)
        };
        let util = load_one(DLL_AVUTIL)?;
        let _swres = load_one(DLL_SWRESAMPLE)?;
        let codec = load_one(DLL_AVCODEC)?;
        let format = load_one(DLL_AVFORMAT)?;
        let f = Ffi {
            lib: format,
            lib_avutil: util,
            lib_avcodec: codec,
            avformat_network_init: sym(format, "avformat_network_init")?,
            avformat_open_input: sym(format, "avformat_open_input")?,
            avformat_find_stream_info: sym(format, "avformat_find_stream_info")?,
            avformat_close_input: sym(format, "avformat_close_input")?,
            av_read_frame: sym(format, "av_read_frame")?,
            av_seek_frame: sym(format, "av_seek_frame")?,
            av_packet_alloc: sym(codec, "av_packet_alloc")?,
            av_packet_free: sym(codec, "av_packet_free")?,
            av_packet_unref: sym(codec, "av_packet_unref")?,
            av_find_best_stream: sym(format, "av_find_best_stream")?,
            avcodec_find_decoder: sym(codec, "avcodec_find_decoder")?,
            avcodec_find_decoder_by_name: sym(codec, "avcodec_find_decoder_by_name")?,
            avcodec_alloc_context3: sym(codec, "avcodec_alloc_context3")?,
            avcodec_parameters_to_context: sym(codec, "avcodec_parameters_to_context")?,
            avcodec_open2: sym(codec, "avcodec_open2")?,
            avcodec_send_packet: sym(codec, "avcodec_send_packet")?,
            avcodec_receive_frame: sym(codec, "avcodec_receive_frame")?,
            avcodec_flush_buffers: sym(codec, "avcodec_flush_buffers")?,
            avcodec_free_context: sym(codec, "avcodec_free_context")?,
            avcodec_get_name: sym(codec, "avcodec_get_name")?,
            avcodec_get_hw_config: sym(codec, "avcodec_get_hw_config")?,
            avcodec_iterate: sym(codec, "av_codec_iterate")?,
            av_hwdevice_ctx_create: sym(util, "av_hwdevice_ctx_create")?,
            av_hwdevice_ctx_alloc: sym(util, "av_hwdevice_ctx_alloc")?,
            av_hwdevice_ctx_init: sym(util, "av_hwdevice_ctx_init")?,
            av_hwdevice_iterate_types: sym(util, "av_hwdevice_iterate_types")?,
            av_hwdevice_find_type_by_name: sym(util, "av_hwdevice_find_type_by_name")?,
            av_hwframe_ctx_alloc: sym(util, "av_hwframe_ctx_alloc")?,
            av_hwframe_ctx_init: sym(util, "av_hwframe_ctx_init")?,
            av_buffer_ref: sym(util, "av_buffer_ref")?,
            av_buffer_unref: sym(util, "av_buffer_unref")?,
            av_frame_alloc: sym(util, "av_frame_alloc")?,
            av_frame_free: sym(util, "av_frame_free")?,
            av_frame_unref: sym(util, "av_frame_unref")?,
            av_strerror: sym(util, "av_strerror")?,
            av_log_set_level: sym(util, "av_log_set_level")?,
            av_log_set_callback: sym(util, "av_log_set_callback")?,
            av_log_format_line2: sym(util, "av_log_format_line2")?,
            av_log_default_callback: sym(util, "av_log_default_callback")?,
            avio_size: sym(format, "avio_size")?,
            avio_enum_protocols: sym(format, "avio_enum_protocols")?,
            av_demuxer_iterate: sym(format, "av_demuxer_iterate")?,
            av_version_info: sym(util, "av_version_info")?,
            avcodec_version: sym(codec, "avcodec_version")?,
            avformat_version: sym(format, "avformat_version")?,
            avutil_version: sym(util, "avutil_version")?,
            avformat_alloc_context: sym(format, "avformat_alloc_context")?,
            avformat_free_context: sym(format, "avformat_free_context")?,
            av_dict_set: sym(util, "av_dict_set")?,
            av_dict_free: sym(util, "av_dict_free")?,
            av_get_pix_fmt: sym(util, "av_get_pix_fmt")?,
            av_get_pix_fmt_name: sym(util, "av_get_pix_fmt_name")?,
            av_hwframe_transfer_data: sym(util, "av_hwframe_transfer_data")?,
            av_hwdevice_get_hwframe_constraints: sym_opt(util, "av_hwdevice_get_hwframe_constraints"),
            av_hwframe_constraints_free: sym_opt(util, "av_hwframe_constraints_free"),
        };
        // Resolve enum ids by name (no hard-coded codec/pixel numbering).
        let nm = CString::new("nv12").unwrap();
        PIX_NV12.store((f.av_get_pix_fmt)(nm.as_ptr()), Ordering::Relaxed);
        let nm = CString::new("p010le").unwrap();
        PIX_P010.store((f.av_get_pix_fmt)(nm.as_ptr()), Ordering::Relaxed);
        let nm = CString::new("d3d11").unwrap();
        PIX_D3D11.store((f.av_get_pix_fmt)(nm.as_ptr()), Ordering::Relaxed);
        let nm = CString::new("d3d11va").unwrap();
        HWDEV_D3D11VA.store((f.av_hwdevice_find_type_by_name)(nm.as_ptr()), Ordering::Relaxed);
        if pix_nv12() < 0 || pix_d3d11() < 0 || hwdev_d3d11va() <= 0 {
            return Err("FFmpeg 运行库异常：无法解析 nv12/d3d11 像素格式或 d3d11va 设备类型".into());
        }
        verify_pinned(&f)?;
        Ok(f)
    }

    pub unsafe fn err_str(&self, code: i32) -> String {
        let mut buf = [0u8; 256];
        (self.av_strerror)(code, buf.as_mut_ptr() as *mut c_char, 256);
        let n = buf.iter().position(|&c| c == 0).unwrap_or(256);
        format!("{} ({})", String::from_utf8_lossy(&buf[..n]), code)
    }

    pub unsafe fn codec_name(&self, codec_id: i32) -> String {
        cstr((self.avcodec_get_name)(codec_id))
    }

    pub unsafe fn version_info(&self) -> String {
        cstr((self.av_version_info)())
    }
}

/// Version pin: the struct layouts above are only valid for the pinned build.
/// A different-version DLL would move fields -> refuse to run with an explicit error.
/// (This replaces the old fork fingerprint guard; it checks public version APIs only.)
pub unsafe fn verify_pinned(f: &Ffi) -> Result<(), String> {
    let vc = (f.avcodec_version)();
    let vf = (f.avformat_version)();
    let vu = (f.avutil_version)();
    let vi = f.version_info();
    if vc != EXPECTED_AVCODEC_VERSION || vf != EXPECTED_AVFORMAT_VERSION || vu != EXPECTED_AVUTIL_VERSION {
        return Err(format!(
            "FFmpeg 版本与钉版不符：avcodec {}.{}.{} / avformat {}.{}.{} / avutil {}.{}.{}（{}），期望 {}。结构体布局按钉版头文件转写，错版 DLL 会损坏内存，拒绝运行。",
            vc >> 16, (vc >> 8) & 0xff, vc & 0xff,
            vf >> 16, (vf >> 8) & 0xff, vf & 0xff,
            vu >> 16, (vu >> 8) & 0xff, vu & 0xff,
            vi, EXPECTED_VERSION_INFO
        ));
    }
    Ok(())
}

/// Layout selftest (hidden subcommand `ffverify`): allocate contexts through the public API
/// and check known default values through the transcribed structs. Catches transcription
/// mistakes at development time; not a startup guard.
pub unsafe fn layout_selftest(f: &Ffi) -> (String, Vec<String>) {
    let mut probes: Vec<(String, bool, String)> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut add = |name: &str, ok: bool, detail: String| {
        if !ok {
            failures.push(format!("{}: {}", name, detail));
        }
        probes.push((name.to_string(), ok, detail));
    };

    let ic = (f.avformat_alloc_context)();
    if ic.is_null() {
        add("avformat_alloc_context", false, "null".into());
    } else {
        let c = fmt_ctx(ic);
        let cname = av_class_name(ic);
        add(
            "AVFormatContext_layout",
            c.nb_streams == 0 && c.streams.is_null() && c.duration == 0 && c.bit_rate == 0 && cname == "AVFormatContext",
            format!("class={:?} nb_streams={} streams_null={} duration={} bit_rate={}", cname, c.nb_streams, c.streams.is_null(), c.duration, c.bit_rate),
        );
        (f.avformat_free_context)(ic);
    }

    let hevc = CString::new("hevc").unwrap();
    let codec = (f.avcodec_find_decoder_by_name)(hevc.as_ptr());
    if codec.is_null() {
        add("avcodec_find_decoder_by_name(hevc)", false, "null".into());
    } else {
        let ctx = (f.avcodec_alloc_context3)(codec);
        if ctx.is_null() {
            add("avcodec_alloc_context3", false, "null".into());
        } else {
            let c = codec_ctx(ctx);
            let cname = av_class_name(ctx);
            add(
                "AVCodecContext_layout",
                c.codec_type == 0
                    && c.width == 0
                    && c.height == 0
                    && c.get_format.is_some()
                    && c.hw_frames_ctx.is_null()
                    && c.hw_device_ctx.is_null()
                    && (c.extra_hw_frames == -1 || c.extra_hw_frames == 0)
                    && c.thread_count > 0
                    && c.pix_fmt == -1
                    && cname == "AVCodecContext",
                format!(
                    "class={:?} codec_type={} {}x{} get_format={} thread_count={} pix_fmt={} extra_hw_frames={} codec={}",
                    cname, c.codec_type, c.width, c.height, c.get_format.is_some(), c.thread_count, c.pix_fmt, c.extra_hw_frames,
                    f.codec_name(c.codec_id)
                ),
            );
            let mut p = ctx;
            (f.avcodec_free_context)(&mut p);
        }
    }

    let fr = (f.av_frame_alloc)();
    if fr.is_null() {
        add("av_frame_alloc", false, "null".into());
    } else {
        let a = frame(fr);
        // AVFrame has no av_class member (it is not an AVClass object); check defaults only.
        add(
            "AVFrame_layout",
            a.format == -1 && a.width == 0 && a.height == 0 && a.nb_samples == 0 && a.ch_layout.nb_channels == 0 && a.pts == i64::MIN && a.data[0].is_null(),
            format!("format={} {}x{} nb_samples={} ch={} pts={} data0_null={}", a.format, a.width, a.height, a.nb_samples, a.ch_layout.nb_channels, a.pts, a.data[0].is_null()),
        );
        let mut p = fr;
        (f.av_frame_free)(&mut p);
    }

    let pk = (f.av_packet_alloc)();
    if pk.is_null() {
        add("av_packet_alloc", false, "null".into());
    } else {
        let p = packet(pk);
        add(
            "AVPacket_layout",
            p.size == 0 && p.stream_index == 0 && p.data.is_null() && p.pts == i64::MIN,
            format!("size={} stream_index={} data_null={} pts={}", p.size, p.stream_index, p.data.is_null(), p.pts),
        );
        let mut q = pk;
        (f.av_packet_free)(&mut q);
    }

    let pj = probes
        .iter()
        .map(|(n, ok, d)| format!("{{\"probe\":\"{}\",\"ok\":{},\"detail\":\"{}\"}}", n, ok, json_escape(d)))
        .collect::<Vec<_>>()
        .join(",");
    let report = format!(
        "{{\"version_info\":\"{}\",\"avcodec_version\":{},\"avformat_version\":{},\"avutil_version\":{},\"pix_nv12\":{},\"pix_p010\":{},\"pix_d3d11\":{},\"hwdev_d3d11va\":{},\"ok\":{},\"probes\":[{}]}}",
        json_escape(&f.version_info()),
        (f.avcodec_version)(), (f.avformat_version)(), (f.avutil_version)(),
        pix_nv12(), pix_p010(), pix_d3d11(), hwdev_d3d11va(),
        failures.is_empty(), pj
    );
    (report, failures)
}

pub fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}
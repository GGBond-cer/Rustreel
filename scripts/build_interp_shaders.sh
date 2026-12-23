#!/usr/bin/env bash
# 编译 Rustreel 插帧 Compute Shader（Windows SDK fxc）
# 注意：fxc 用 `/T:cs_5_0` 形式的开关，MSYS 会把它当路径转换，必须关闭参数转换。
set -euo pipefail
cd "$(dirname "$0")/.."

export MSYS2_ARG_CONV_EXCL='*'
export MSYS_NO_PATHCONV=1

FXC="C:\\Program Files (x86)\\Windows Kits\\10\\bin\\10.0.26100.0\\x64\\fxc.exe"
SRC='shaders\\interp.hlsl'

build() {
  local entry="$1" out="$2"; shift 2
  echo "== $entry -> $out $*"
  "$FXC" /nologo /T cs_5_0 "/E:$entry" "/Fo:$out" "$@" "$SRC"
}

build cs_nv12_to_rgb 'shaders\\nv12_rgb.cso'
build cs_y_down     'shaders\\y_down.cso'
build cs_flow_predict 'shaders\\flow_predict.cso'
build cs_flow_refine  'shaders\\flow_refine.cso'
# v1.0.68 方案A：refine 编译期特化（常量半径全展开）。q0/q1 用 R=2，q2 用 R=3。
build cs_flow_refine  'shaders\\flow_refine_r2.cso' '/DREFINE_R=2'
build cs_flow_refine  'shaders\\flow_refine_r3.cso' '/DREFINE_R=3'
build cs_flow_smooth  'shaders\\flow_smooth.cso'
# v1.1.2：画质档光流场 5x5 可分离盒式平滑
build cs_flow_blur    'shaders\\flow_blur.cso'
build cs_blend      'shaders\\blend.cso'
# v1.1.2：画质档专用合成（双向 warp 按时间加权，去置信度逐像素切换）
build cs_blend_q    'shaders\\blend_q.cso'
build cs_occl_mask  'shaders\\occl_mask.cso'
build cs_occl_blur  'shaders\\occl_blur.cso'
build cs_cut        'shaders\\cut.cso'
build cs_diff       'shaders\\diff.cso'
build cs_jitter     'shaders\\jitter.cso'
build cs_jitter_flow 'shaders\\jitter_flow.cso'

# DIS（Dense Inverse Search）光流内核
build cs_dis_down     'shaders\\dis_down.cso'
build cs_dis_grad     'shaders\\dis_grad.cso'
build cs_dis_tensor   'shaders\\dis_tensor.cso'
build cs_dis_init_s   'shaders\\dis_init_s.cso'
build cs_dis_prop     'shaders\\dis_prop.cso'
build cs_dis_dens     'shaders\\dis_dens.cso'
build cs_dis_vr_prep  'shaders\\dis_vr_prep.cso'
build cs_dis_vr_derivs 'shaders\\dis_vr_derivs.cso'
build cs_dis_vr_coeff 'shaders\\dis_vr_coeff.cso'
build cs_dis_vr_sor   'shaders\\dis_vr_sor.cso'
build cs_dis_up_next  'shaders\\dis_up_next.cso'
build cs_dis_out      'shaders\\dis_out.cso'

ls -l shaders/*.cso

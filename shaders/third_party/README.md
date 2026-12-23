# Third-party shader headers

## AMD FidelityFX Contrast Adaptive Sharpening (CAS)

- Files: `ffx_cas.h`, `ffx_a.h`
- Source: https://github.com/GPUOpen-Effects/FidelityFX-CAS
  (`ffx-cas/ffx_cas.h`, `ffx-cas/ffx_a.h`)
- Copyright: Advanced Micro Devices, Inc.
- License: MIT (license text is preserved at the top of both header files)

## AMD FidelityFX Super Resolution 1 (FSR 1) — EASU

- Files: `ffx_fsr1.h`, `ffx_a_fsr.h`
- Source: https://github.com/GPUOpen-Effects/FidelityFX-FSR
  (`ffx-fsr/ffx_fsr1.h`, `ffx-fsr/ffx_a.h`)
- Version: v1.20210629 (see header banner)
- Copyright: Advanced Micro Devices, Inc.
- License: MIT (`FIDELITYFX_FSR_LICENSE.txt`; license text is also preserved
  at the top of both header files)
- Usage: only the single-pass spatial upscaler `FsrEasuF` (EASU) is used by
  `shaders/fsr_easu_nv12.hlsl` (NV12 luma) and `shaders/fsr_easu_rgba.hlsl`
  (interpolated RGBA frames). RCAS is not used (the project keeps AMD CAS as
  its own post pass). `ffx_a_fsr.h` is the FSR-1-shipped `ffx_a.h` variant kept
  separate from the older CAS copy because it provides the `APrxMedRcpF3` /
  `AFractF1` / `AGtZeroF3` helpers required by `ffx_fsr1.h`.

Only the standalone legacy HLSL headers are vendored here. No FidelityFX
SDK runtime, host library, or other effects are included.
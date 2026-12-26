# ebur128 — 第三方许可说明

- 包名与钉版版本：`ebur128 0.1.11`（`Cargo.toml` 使用精确版本 `=0.1.11`）。
- crates.io SHA-256：`a4cc730f4c2c61221890fbec2ccc3dd645e93a5e83d67c4ccd3552d90f513149`
- 上游仓库：https://github.com/sdroege/ebur128 （crates.io: https://crates.io/crates/ebur128/0.1.11）
- 许可证：MIT（全文见同目录 `LICENSE`，版权归属 Jan Kokemüller (2011) 与 Sebastian Dröge (2020)）。
- 使用范围：ITU-R BS.1770 / EBU R128 响度（Integrated / Short-term）与 4 倍过采样 True Peak 测量。
  仅在音量均衡开启且测量线程收到 PCM 时调用；关闭均衡时不调用。
- 构建特性：使用默认特性（纯 Rust 实现），**不启用 `c-tests`**（因此不引入 C 编译或 libclang 构建依赖）。
- 许可兼容性：本项目以 GPL-3.0-only 发布，MIT 许可证与 GPL-3.0 兼容，随包附带本许可证全文即满足其署名与许可保留要求。
- 同包间接依赖 `dasp_frame 0.11.0`、`dasp_sample 0.11.0`（MIT OR Apache-2.0，本项目按 MIT 使用），说明见 `../dasp/README.md`。
- 音频 DSP 侧的前瞻增益平滑、6 dB 上限前瞻保险限幅器与固定延迟旁路由本仓库 `src/loudness.rs` 自行实现，非 ebur128 附带代码。

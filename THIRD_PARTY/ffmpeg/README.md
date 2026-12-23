# FFmpeg 运行库（第三方组件）合规与来源说明

Rustreel 的解码后端使用**官方 FFmpeg** 的 LGPL 共享库构建，运行时从 exe 同目录
**动态加载**（`LoadLibraryExW` 绝对路径 + `GetProcAddress`，无导入表链接）。
本仓库**不包含任何 FFmpeg 二进制**；DLL 由 `scripts/fetch-ffmpeg.ps1` 按钉版
URL + SHA256 获取，发布包随附。

## 1. 钉版信息

| 项 | 值 |
|---|---|
| 构建发布方 | BtbN/FFmpeg-Builds（https://github.com/BtbN/FFmpeg-Builds） |
| Release tag | `autobuild-2026-12-21-12-44`（不可变日期版快照） |
| 资产 | `ffmpeg-n8.1.4-43-gfc652537fd-win64-lgpl-shared-8.1.zip` |
| 资产 URL | https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-12-21-12-44/ffmpeg-n8.1.4-43-gfc652537fd-win64-lgpl-shared-8.1.zip |
| zip SHA256 | `0098a4e9d21d84b2fe73c335292f239e980f696ec9c8c481f1a9e6eada57cea2` |
| FFmpeg 版本 | `n8.1.4-43-gfc652537fd-20261221`（release/8.1 分支，n8.1.4 之后 43 个提交） |
| FFmpeg 源码 commit | `fc652537fd46691a7f29c9dcd2de4aaca45cec6f`（2026-12-17） |
| 库版本 | avcodec 62.28.104 / avformat 62.12.104 / avutil 60.26.104 |
| 许可证 | **LGPL-3.0**（构建含 `--enable-version3`；见 `LICENSE.txt`，其并入 GPL-3.0，见 `GPL-3.0.txt`） |
| 编译器 | gcc 16.2.0（crosstool-NG 1.29.0.36_fbb6372，x86_64-w64-mingw32 交叉） |

## 2. 随附 DLL 清单（实测体积与 SHA256）

只分发播放链路需要的 DLL；avfilter/avdevice/swscale **不进包**
（色彩转换走 GPU shader，音频重采样走 WASAPI AUTOCONVERTPCM）。
swresample 是 avcodec 的内部链接依赖（FFmpeg 5.x 起），必须随附，但 Rustreel
不调用其任何导出。

| DLL | 体积 | SHA256 |
|---|---|---|
| avcodec-62.dll | 89.91 MB | `61d1f978f489259d60ba21b16fa122e4024d83c88a228b8f219a6149f00101a0` |
| avformat-62.dll | 19.02 MB | `e91646de1697eed532a0ef3d9a59e2d0cb3f059090e04139c7e0c8db359e54b1` |
| avutil-60.dll | 2.89 MB | `7e7b2fc95a3c9ed68442b39347ca5a65457b58d82078023ea4105487bd84b4e7` |
| swresample-6.dll | 0.71 MB | `a15c2f02b897d7b514f075f60d77a188ba0914277ca019a539e63fd7c37a567a` |

合计 **112.5 MB**。BtbN 预编译把全部编码器（aom/svt-av1/rav1e/vpx/kvazaar 等）与
dav1d 软解编入 avcodec；Rustreel **运行时严格硬解**（get_format 只接受 D3D11，
无软解回退），这些组件不会被调用。若后续需要压缩体积，可按同一源码 commit
自构建裁剪版（砍编码器/dav1d/avfilter/avdevice，预计 25–40 MB），头文件一致、
结构体布局不变。

## 3. 对应源码获取方式（LGPL 要求）

- FFmpeg 源码（与二进制完全对应的版本）：
  ```
  git clone https://github.com/FFmpeg/FFmpeg.git
  git checkout fc652537fd46691a7f29c9dcd2de4aaca45cec6f
  ```
  或下载该 commit 的源码包：
  https://github.com/FFmpeg/FFmpeg/archive/fc652537fd46691a7f29c9dcd2de4aaca45cec6f.zip
- 构建脚本与配置（BtbN）：https://github.com/BtbN/FFmpeg-Builds
  （release `autobuild-2026-12-21-12-44` 对应的仓库快照；构建配置见下节）
- 原始 zip 不入库；BtbN 会清理旧 release，可按上节 URL 下载后用 SHA256 校验，或从本地留档恢复

## 4. 构建配置（ffprobe -buildconf 实测输出）

```
--prefix=/ffbuild/prefix --pkg-config-flags=--static --pkg-config=pkg-config
--cross-prefix=x86_64-w64-mingw32- --arch=x86_64 --target-os=mingw32
--enable-version3 --disable-debug --enable-shared --disable-static
--disable-w32threads --enable-pthreads --enable-iconv --enable-zlib
--enable-libxml2 --enable-libzimg --enable-libvmaf --enable-fontconfig
--enable-libharfbuzz --enable-libfreetype --enable-libfribidi --enable-lcms2
--enable-vulkan --enable-libshaderc --enable-libdav1d --enable-libvorbis
--enable-librav1e --enable-librsvg --disable-libxcb --disable-xlib
--disable-libpulse --enable-gmp --enable-lzma --enable-liblcevc-dec
--enable-opencl --enable-amf --enable-libaom --disable-avisynth
--enable-chromaprint --disable-libdavs2 --disable-libdvdread --disable-libdvdnav
--disable-libfdk-aac --enable-ffnvcodec --enable-cuda-llvm --disable-frei0r
--enable-libgme --enable-libkvazaar --enable-libaribb24 --enable-libaribcaption
--enable-libass --enable-libbluray --enable-libjxl --enable-libmp3lame
--enable-libopus --enable-libplacebo --enable-librist --enable-libssh
--enable-libtheora --enable-libvpx --enable-libwebp --enable-libzmq --enable-lv2
--enable-libvpl --enable-openal --enable-liboapv --enable-libopencore-amrnb
--enable-libopencore-amrwb --enable-libopenh264 --enable-libopenjpeg
--enable-libopenmpt --disable-librubberband --enable-schannel --enable-sdl2
--enable-libsnappy --enable-libsoxr --enable-libsrt --enable-libsvtav1
--enable-libtwolame --enable-libuavs3d --disable-libdrm --enable-vaapi
--enable-vapoursynth --disable-libvidstab --enable-libvvenc --disable-whisper
--disable-libx264 --disable-libx265 --disable-libxavs2 --disable-libxvid
--disable-libzvbi --extra-cflags=-DLIBTWOLAME_STATIC --extra-cxxflags=
--extra-libs=-lgomp --extra-ldflags=-pthread --extra-ldexeflags=
--cc=x86_64-w64-mingw32-gcc --cxx=x86_64-w64-mingw32-g++
--ar=x86_64-w64-mingw32-gcc-ar --ranlib=x86_64-w64-mingw32-gcc-ranlib
--nm=x86_64-w64-mingw32-gcc-nm --extra-version=20261221
```

注意：**未启用 `--enable-gpl`、未启用 `--enable-nonfree`**（x264/x265/fdk-aac 均
disable），因此该构建整体为 LGPL-3.0，可随闭源应用以动态链接方式分发。

## 5. 动态链接与用户替换权（LGPL 合规要点）

- Rustreel 通过运行时 `LoadLibraryExW`（绝对路径，仅 DLL 所在目录 + System32
  搜索）加载上述 DLL，**不静态链接、无导入表依赖**；
- 用户可以用同一库版本（avcodec 62.28.104 / avformat 62.12.104 / avutil 60.26.104）
  的自行构建替换 exe 同目录的 DLL，程序照常工作（满足 LGPL「可重新链接/替换库」
  要求）；`ffverify` 子命令可校验替换后的版本与结构体布局；
- 程序启动时做**版本钉扎校验**（公共版本 API）：不同库版本的 DLL 字段布局不同，
  错版加载会损坏内存，因此明确报错退出而不是静默运行；
- 本目录 `LICENSE.txt`（LGPL-3.0）与 `GPL-3.0.txt` 随发布包附带。

## 6. 免责声明

Rustreel 是第三方开源学习项目，与抖音（Douyin）及其母公司字节跳动（ByteDance）
**无任何官方关联、授权或背书**。项目不再包含、加载或依赖任何字节跳动闭源组件。
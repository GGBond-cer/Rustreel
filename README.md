<p align="center"><img src="icons/rustreel.ico" width="96" height="96" alt="Rustreel"></p>

<h1 align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/GGBond-cer/Rustreel/main/icons/rustreel-wordmark-modern.png"><source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/GGBond-cer/Rustreel/main/icons/rustreel-wordmark-modern-black.png"><img src="icons/rustreel-wordmark-modern-black.png" width="340" alt="Rustreel"></picture></h1>

<p align="center"><b>原生、轻量级 Rust 桌面客户端，抖音视频与抖音/B站/斗鱼三平台直播</b></p>

<p align="center">
  <a href="https://github.com/GGBond-cer/Rustreel/releases/latest"><img src="https://img.shields.io/github/v/release/GGBond-cer/Rustreel?style=flat&label=%E6%9C%80%E6%96%B0%E7%89%88%E6%9C%AC&color=d9606b" alt="最新版本"></a>
  <a href="https://github.com/GGBond-cer/Rustreel/releases"><img src="https://img.shields.io/github/downloads/GGBond-cer/Rustreel/total?style=flat&label=%E4%B8%8B%E8%BD%BD&color=d9606b" alt="下载"></a>
  <a href="https://github.com/GGBond-cer/Rustreel/stargazers"><img src="https://img.shields.io/github/stars/GGBond-cer/Rustreel?style=social" alt="Stars"></a>
  <img src="https://img.shields.io/badge/Windows%2011-555555?style=flat" alt="Windows 11">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--only-555555?style=flat" alt="license"></a>
</p>

<img width="2133" height="1149" alt="主界面演示图片" src="https://github.com/user-attachments/assets/04f1925b-4bf2-44c8-bf88-8c042e489767" />
<img width="1184" height="860" alt="设置界面" src="https://raw.githubusercontent.com/GGBond-cer/Rustreel/main/icons/readme-settings.png" />
<img width="1800" height="1075" alt="三平台直播多屏界面" src="https://raw.githubusercontent.com/GGBond-cer/Rustreel/main/icons/readme-live-multi.png" />

使用 Rust 编写，原生 Win32 窗口 + Direct2D/Direct3D 渲染；抖音扫码登录期间启用 WebView2 完成扫码登录，B站/斗鱼使用纯 Rust 扫码登录，不嵌入浏览器。

> [!IMPORTANT]
> Rustreel 是个人开源学习项目，与抖音、哔哩哔哩、斗鱼及字节跳动、哔哩哔哩、斗鱼旗下任何产品没有任何官方关联、授权或背书；各平台的名称和商标归其所有者所有。解码后端为官方 FFmpeg（LGPL-3.0，运行时动态加载），项目不包含、不加载任何上述平台的闭源组件。
>
> Rustreel 只是本地播放与工具客户端，本身不提供任何内容，也不在任何服务器上存储或转发内容；视频、直播画面、弹幕、封面等内容的版权归各平台和创作者/主播所有。所有数据仅存储于本地，零遥测收集；各平台登录凭据经加密仅保存在本机，不上传、不共享。
>
> Rustreel 不内置、不提供也不推荐任何片源、下载源或账号共享服务，所有内容均来自对应平台公开接口，播放、下载与互动均使用用户本人账号，不规避任何付费鉴权。下载保存的文件请仅用于个人观看，尊重创作者和平台的版权。请仅使用个人账号并遵守对应平台条款与所在地区法律法规；因使用本项目导致的账号风险或平台处置，由使用者自行承担。第三方运行库与用户自定义配置、外部工具均由用户自行确认其合法性。

当前版本：**1.1.29**（许可证：GPL-3.0-only；解码后端为官方 FFmpeg LGPL 动态链接）

## 功能概览

- 顶部导航、左侧栏目、视频播放区与右侧互动栏
- 精选、推荐（抖音原版 `tab/feed` 推荐流，登录后为个性化推荐）、关注（hover 显示关注中正在直播的账号浮层，可点击直接看直播）、朋友、搜索、直播、通知、消息
- 评论区 1:1 双 Tab 抽屉：「评论」含大家都在搜、全部评论(N)、最热/最新切换、回复/分享/点赞、展开回复、底部圆角输入条（图片/@/表情面板/发送）；「TA的作品」两列封面网格，支持滚动加载与点击播放（不含 AI 与相关推荐）
- 视频右键菜单与右侧「更多（…）」菜单（不感兴趣 / 举报 / 下载视频 / 复制链接 / 清屏）
- 右侧上下切换箭头可点击（与键盘 ↑↓ 一致，带滑屏动画与双向预取；上一条/下一条均预热）
- 冷启动首屏快路径：上次推荐页快照 `feed_cache.json` 本地 1 ms 级加载，同时后台刷新网络推荐流
- 首次启动时优先 HEVC 1080p，低清档位会被实际分辨率校验拒绝
- 控制条「智能」即画质选项：智能 = 自动使用当前视频的最高画质；菜单含 智能 / HEVC 1080p / H.264 1080p / 720p / 576p，选固定档位后按钮显示档位名，切换保留播放进度，邻近视频预取同步按所选档位
- 解复用预读队列（240 包 ≈ 3.3 s）：解码线程不再被单包 `av_read_frame` 的 CDN 延迟阻塞，消除「音频在播、画面停住、HUD 0 fps」的饥饿卡顿
- 分享面板：本地生成二维码、复制链接、复制分享口令
- 左侧「我的」客户端内页面：作品 / 喜欢 / 收藏 / 观看历史 / 稍后再看（登录态）
- 完整快捷键（对齐官方「键盘快捷键」弹窗）：`Z` 点赞、`C` 收藏、`G` 关注、`F` 作者主页、`X` 评论、`V` 复制分享口令、`P` 推荐给朋友、`R` 不感兴趣、`N` 相关推荐、`B` 弹幕、`J` 清屏、`K` 自动连播、`Y` 网页内全屏、`H/F11` 全屏、`L` 稍后再看、`U` 小窗模式、`Shift +/-` 音量、`↑/↓` 切换视频、`←/→` 快进快退（长按 → 2 倍速）、`Space` 暂停、`M` 静音、`F1` 快捷键帮助（三分类弹窗，支持恢复默认/保存）；输入框未聚焦时 `W/A/S/D` 等同方向键
- 登录保持：CookieJar 接收并持久化服务端 `Set-Cookie` 续期，固定 `msToken`/`UIFID`，登录收尾等待凭据稳定后落盘，会话 Cookie 过期自动回写 `login.json`；会话过期先向 profile/self 二次复核再判定，登录失效时右上角显示未登录占位头像与红色「登录」按钮
- 个性化与观看历史：推荐流/评论请求携带 `uifid` 与 `x-tt-argus` 头走网页版推荐算法；当前视频进入后上报 `history/write`，长视频离开时上报 `play/progress`
- 搜索框：聚焦描边高亮、清除按钮、输入防抖联想（170 ms）下拉列表、↑↓ 选择 / Enter 提交 / Esc 收起
- 左侧「推荐」悬停/选中显示刷新图标，点击强制刷新推荐流；小窗模式（`U`，380×660）使用精简播放条（播放/暂停、时间、进度条、`U 还原`）
- 左下角「设置」菜单（齿轮图标）：性能监测、关闭时最小化到托盘、记住窗口位置与大小、开机自启、键盘快捷键、关于 Rustreel；偏好持久化于 `prefs.json`，窗口几何写入 `window.json`；系统托盘支持左键恢复窗口、右键显示/退出；右键菜单「下载视频」真实下载到 `下载\Rust-DY`，「举报」打开五类原因选择弹窗并记录本地举报日志
- 搜索增强：空焦点展示搜索历史（可清空，持久化 `search_history.json`）+ 抖音热榜（`/aweme/v1/web/hot/search/list/`，20 条）；搜索结果页顶部提供「综合 / 最多点赞 / 最新发布」分类切换；`Q` 打开新窗口，`Shift+Q` 关闭当前窗口
- 关注直播浮层：面板收窄至 156px、最多同时显示 5 个主播，昵称最多显示 5 个字（超出省略），支持滚轮逐行真实滚动并带滚动条；仅鼠标悬停在「关注」时才从关注项展开，移入浮层保持、移出后关闭并复位
- 直播广场：抖音 / B站 / 斗鱼三页签与平台内搜索，我的关注头像条
- 直播间：滚动弹幕 / 聊天流、贡献榜领奖台 TOP3、在线人数、画质切换（已登录默认最高画质）
- 直播多屏：三平台直播间任意组合同看，支持双屏 / 三屏 / 四屏；点击空格可搜索并添加或更换直播间，点击任意画面切换为有声画面；每格独立音量、画质与性能 HUD，多格可同时有声，支持单格最大化 / 还原与关闭
- 三平台账号：顶栏账号下拉与设置账号管理，抖音 / B站 / 斗鱼扫码登录各自独立；登录凭据经 DPAPI 加密仅保存在本机，不写入日志
- 自适应缩放：以 1280×720 为设计基准，随窗口物理尺寸动态缩放整套 UI 与图标（小窗按比例缩小至 0.6，中窗/全屏上限 1.0；2K 全屏由 2.0 降为 1.0，图标与 UI 缩小一半）
- 无边框窗口、四角圆角、全屏与窗口控制
- 弹幕：只读弹幕列表接口 `/aweme/v1/web/danmaku/list/` 按播放时间在舞台顶部滚动渲染（白字黑描边、贪心分轨不重叠，随暂停/seek/倍速同步）；第一枚「弹」开关弹幕，第二枚「弹」打开弹幕设置（不透明度 100%/70%/40%、显示区域 顶部/上半屏/全屏、字号 小/标准/大）；登录用户在输入框回车或点「发送」做本机乐观上屏并提示仅本机可见（网页端弹幕写入接口需登录签名，未对接）
- 交互：全界面悬停光标切换（按钮、互动栏、进度条显示手型，移开恢复箭头），可点控件带约 110 ms 淡入/淡出的悬停高亮；评论区独立 worker 加载、切条自动重载、失败可点击重试
- 未登录状态使用游客会话；登录凭据经 DPAPI 加密保存于本地，不写入日志；会话过期时提示重新登录
- 纯 Rust 原生实现（二维码编码器 `src/qr.rs` 无第三方依赖）

## 性能

实测数据（Windows 11，窗口最大化 2560×1380，登录态；CPU 为单核口径，100% = 占满 1 个逻辑核心）：

| 场景 | 内存（工作集） | CPU 单核均值 | CPU 单核峰值 | 进程数 |
| --- | --- | --- | --- | --- |
| 冷启动（20 s） | 165.9 MB | 12.44% | 28.32% | 1 |
| 待机/暂停 | 134.8 MB | — | — | 1 |
| 视频播放 | 138.8 MB | 9.05% | 15.76% | 1 |
| 直播观看 | — | 11.25% | 20.87% | 1 |

单进程运行，纯观看路径不拉起 WebView2 子进程，稳态内存 140 MB 级。


## 构建

环境：Windows 11、Rust 工具链、WebView2 Runtime。

```powershell
cargo build --release --offline
```

可执行文件输出到 `target\release\Rustreel.exe`。依赖已缓存在本机时可直接离线构建；全新环境需先联网执行 `cargo fetch`。

> 签名用的 websign / feed 盐值默认值已内置在 `build.rs`，随源码公开，任何人都能从源码或构建产物中提取，不要在其中放私密信息。需要替换时可通过环境变量 `RUSTREEL_WEBSIGN_SALT` / `RUSTREEL_FEED_SALT` 覆盖（设为空串时回退到内置默认值）。

### FFmpeg 运行库（必需）

播放需要官方 FFmpeg LGPL 共享库（钉版 BtbN n8.1.4 构建，avutil-60 / swresample-6 /
avcodec-62 / avformat-62 四个 DLL），放在 exe 同目录。仓库不带二进制，用获取脚本下载（钉版
URL + SHA256 校验）：

```powershell
.\scripts\fetch-ffmpeg.ps1 -OutDir .\target\release
.\target\release\Rustreel.exe ffverify   # 版本钉扎 + 结构体布局自检
```

DLL 缺失/损坏/版本不符时程序会明确报错退出，不会静默黑屏。许可证、源码获取方式
与构建配置见 `THIRD_PARTY/ffmpeg/README.md`。

## 测试

```powershell
cargo test --offline
```

## 打包与发布

- 便携版：ZIP 内为 `Rustreel.exe` + 四个 FFmpeg DLL + `THIRD_PARTY/` 许可材料 + `LICENSE` + `README.md`，解压到任意目录即可运行；`scripts/package-portable.ps1` 生成。
- 安装版：`packaging/Rustreel.iss`（Inno Setup 6）脚本，输出安装程序。
- **卸载与更新状态保护**：安装器更新前会备份 `login.json`、`guard.json`、`prefs.json` 等状态文件以及完整的 `webview2-profile`，检测到状态目录缺失或受损时自动恢复；卸载器默认保留登录态和设置（交互卸载会询问，静默卸载仅在显式传 `/CLEARDATA` 时清理）。验证旧版卸载器或 `/CLEARDATA` 清理路径前，仍必须先完整备份真实状态目录 `%LOCALAPPDATA%\Rustreel`，并在隔离的 `LOCALAPPDATA` 或独立测试账户下运行；`DOUYIN_RS_STATE` 只隔离应用自身，不能阻止 Inno 卸载器清理真实状态目录。验证结束需确认真实状态目录完整未变。
- **不做代码签名，也不使用 UPX 或单文件内嵌**。首次运行 SmartScreen 可能提示「Windows 已保护你的电脑」，点「更多信息 → 仍要运行」即可。


## 许可证

- 本项目以 **GNU General Public License v3.0（GPL-3.0-only）** 发布，全文见 `LICENSE`。
- FFmpeg 为 LGPL-3.0 动态链接的第三方组件，许可与源码获取方式见 `THIRD_PARTY/ffmpeg/README.md`。
- 响度测量库 `ebur128`（MIT）及其间接依赖 `dasp_frame` / `dasp_sample`（按 MIT 选用）的许可全文与版本钉扎说明见 `THIRD_PARTY/ebur128/` 与 `THIRD_PARTY/dasp/`。

## 说明

- 本仓库只包含源码与运行资源，不包含登录状态、Cookie、日志及构建产物（README 展示图除外）。
- 默认状态目录为 `%LOCALAPPDATA%\Rustreel`。
- `src/live_ext/viewers.rs` 中的 `DOUYU_SECRET` 为斗鱼网页端公开前端签名常量，来源为斗鱼网页端公开脚本，与 `build.rs` 中 feed/websign 盐值同属公开前端常量，不是账号凭据；已列入脱敏扫描白名单。

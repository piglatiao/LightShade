<p align="center">
  <img src="assets/lightshade.svg" width="80" alt="LightShade 图标" />
</p>

<h1 align="center">LightShade</h1>

<p align="center">基于 Rust 的轻量级 Windows 壁纸工具</p>
<p align="center"><strong>单 EXE 发布 · 不到 1 MB · Windows 原生界面</strong></p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Native-DEA584?logo=rust&amp;logoColor=white" alt="Rust Native" />
  <img src="https://img.shields.io/badge/Windows-x64-0078D4" alt="Windows x64" />
  <img src="https://img.shields.io/badge/Size-862_KiB-0F766E" alt="程序大小 862 KiB" />
</p>

LightShade 支持图片与视频壁纸、多显示器配置和图片轮播。使用 Rust 编写，直接调用 Windows 原生接口，以精简的单文件程序提供日常壁纸管理功能。

## 📦 单文件发布

| 项目 | 说明 |
| --- | --- |
| 发布形式 | 单个 `LightShade.exe`，免安装 |
| 当前体积 | **862 KiB**（882,688 字节，约 0.84 MiB），**不到 1 MB** |
| 运行平台 | Windows x64 |
| 运行依赖 | Windows 系统自带的图像与媒体组件 |

无需附带资源目录，也无需安装 Rust、Python 或 WebView 运行环境。上述大小为当前 Release 程序体积，不包含用户壁纸文件。

## ✨ 功能特性

- **图片与视频壁纸**：支持 JPG/JPEG、PNG、BMP 和 MP4；视频提供静音、循环及全屏/锁屏自动暂停选项。
- **多显示器管理**：为指定显示器或全部屏幕应用壁纸，各屏独立保存图片与裁剪设置。
- **按屏幕比例裁剪**：提供填充、适应、拉伸与手动裁剪，应用前可按目标显示器比例预览。
- **缩略图壁纸库**：支持拖入文件、最近使用记录和当前壁纸标记。
- **图片轮播与托盘操作**：支持顺序/随机轮播、间隔设置、暂停/继续和下一张，可选开机启动。

## 🚀 快速开始

1. 将 `LightShade.exe` 放在固定目录，双击运行。
2. 在“我的壁纸”中点击“导入文件”，或直接拖入图片、MP4 视频。
3. 选择目标显示器或“全部屏幕”，在右侧调整显示方式、裁剪或视频选项。
4. 点击“应用到…”完成设置。需要自动切换图片时，打开“轮播”配置播放列表和间隔。

**托盘左键**打开壁纸库；**托盘右键**提供快速换图、暂停/恢复视频、下一张和退出等操作。关闭界面后程序继续驻留托盘。退出程序会停止视频壁纸，图片壁纸继续保留。

## 🦀 技术栈

采用 **Rust + Win32** 构建原生桌面程序，使用 **Windows Imaging Component（WIC）** 解码图片，使用 **Media Foundation** 处理视频。Rust 原生编译与 Windows 系统组件兼顾运行效率和发布体积。

视频建议使用 H.264 编码的 MP4。配置与缓存保存在 `%LOCALAPPDATA%\LightShade`，原始图片和视频保留在所选位置。

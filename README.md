# 桌面提醒

跨平台桌面提醒。安装包是一颗原生程序，不打包浏览器，也不带一套 Java 运行时。Windows、macOS、Linux 共用同一套调度和界面。

界面用 [Slint](https://slint.dev)（Fluent 风格，软件渲染）。提醒规则、校验、到期计算和磁盘存储在 `core/`，不依赖窗口，可以用 `cargo test -p reminder-core` 单独跑。

## 能做什么

- 标题和正文
- 三种时间：若干分钟后、指定到某一分钟、5 段 Cron（分 时 日 月 周）
- Cron 输入时在一块矮列表里预览最近 10 次，可用滚轮滚动
- 三种输入都会在字段下给出具体错误
- 列表里可改、可删。已经触发过的提醒改时间后再保存，会重新启用
- 数据写在本机数据目录，原子替换并保留上一份 `.bak`。主文件损坏时从备份恢复；版本比程序新时拒绝覆盖
- 关掉主窗口后进程继续跑，到点仍会弹出提醒。Linux Mint（Cinnamon）用系统 XEmbed 托盘，左键重新打开主窗口，右键是「显示主窗口 / 退出」。KDE 等提供 StatusNotifier 的桌面走另一套托盘。再启动一次程序也会把窗口叫回来
- 弹窗停在主显示器正中，不自动消失。可以选 5 分钟、15 分钟、30 分钟或 1 小时后再响一次。多显示器按系统主屏的坐标摆放
- 每条提醒可以开关铃声。不选文件时用内置提示音，也可以换成 wav、mp3、ogg、flac（15 MB 以内）
- 列表、表单、Cron 预览、文件选择和弹窗正文都可以用滚轮滚动。输入框支持 Ctrl+A 全选（macOS 上全选是 Command+A）

## 构建

需要 Rust 1.92 或更新。

在项目根目录执行：

```bash
cargo test -p reminder-core
cargo build --release -p reminder-desktop
./target/release/reminder-desktop
```

Linux 运行时需要 `libfontconfig`、`libasound`、`libxkbcommon`、`libxcb`。编译时如果没有 `fontconfig.pc`，本目录的 `.cargo/config.toml` 会使用 `packaging/pkgconfig/fontconfig.pc`。有开发包时也可以直接安装 `libfontconfig1-dev`。

Linux Mint Cinnamon 的面板是传统系统托盘，不提供 `org.kde.StatusNotifierWatcher`。程序在检测到 `_NET_SYSTEM_TRAY_S0` 时嵌入 XEmbed 图标。没有这块托盘时才退回 StatusNotifier。纯 Wayland 会话两种都没有，关掉窗口后只能再次运行程序把它叫回来。

和成熟企业通知产品的差距写在 `docs/enterprise-gap.md`。

Windows 发布构建不弹控制台。macOS 的菜单栏图标由 Slint 的状态项实现。

## 数据目录

| 系统 | 位置 |
| --- | --- |
| Linux | `$XDG_DATA_HOME/reminder-desktop`，否则 `~/.local/share/reminder-desktop` |
| macOS | `~/Library/Application Support/ReminderDesktop` |
| Windows | `%APPDATA%\ReminderDesktop` |

`reminders.json` 是提醒，`reminders.json.bak` 是上一份，`app.log` 是运行日志。

## 时间规则

- 延迟从保存或重新启用的那一刻起算，精确到秒
- 指定时间必须晚于现在，精确到分钟
- Cron 不写秒。日和周都写了限制时，满足其中一个就触发
- 保存 Cron 后从保存时刻之后的下一次开始，不会把创建之前的周期补出来
- 程序没开的时候错过的周期，重新打开后合并成一条弹窗，并写明错过了多少次

开发自检：`reminder-desktop --check` 不打开窗口。`--smoke` 打开窗口后马上退出。

## 打包

在项目根目录执行：

```bash
./packaging/package.sh
```

脚本会做 release 构建、跑一遍 `--check`，再把单个程序放进 `dist/`。Linux 和 macOS 是 `.tar.gz`，Windows 是 `.zip`。包没有签名，也没有安装向导。

推送 `v*` 标签，或在 GitHub Actions 里手动运行 Package，会打出三个包：Linux x86_64、macOS Apple 芯片（aarch64）、Windows x86_64。标签推送还会把这些包挂到对应的 GitHub Release。

### 安装包和发布

在 GitHub Actions 里手动运行 **Release**，可以直接对当前分支打出各平台的安装包，并创建对应的 GitHub Release（自动建 `vX.Y.Z` 标签，指向触发时的提交；标签已存在会提前报错）：

- Windows：`reminder-desktop-<版本>-windows-x86_64-setup.exe`，NSIS 安装程序，装到用户目录，不需要管理员权限
- macOS：`reminder-desktop-<版本>-macos-aarch64.dmg`，打开后把「桌面提醒」拖进 Applications
- Linux：`reminder-desktop_<版本>_amd64.deb`，`sudo apt install ./reminder-desktop_<版本>_amd64.deb` 安装，依赖自动补齐

版本号可以在运行时填，留空则取 `app/Cargo.toml` 里的 `version`（发新版前先递增它）。三个打包脚本也可以在本机单独跑：`packaging/linux-deb.sh`、`packaging/macos-dmg.sh`（仅 macOS）、`packaging/windows-installer.sh`（仅 Windows 的 Git Bash）。安装包没有签名：Windows 的 SmartScreen 选「仍要运行」，macOS 首次打开在「访达」里右键 → 打开。

macOS 的 `.icns` 图标由 `app/assets/icon-128.png` 缩放生成，换成 1024x1024 的源图会更清晰。

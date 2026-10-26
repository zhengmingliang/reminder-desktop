#!/usr/bin/env bash
# 打一个 .deb 安装包到 dist/：原生二进制 + 桌面入口 + 应用图标。
# 依赖不靠猜：按 ldd 的实际 NEEDED 逐个查所属包。没有 GPG 密钥时产出未签名包，
# 签名与仓库分发（debsign / reprepro）需要维护者自己的密钥，不在本脚本范围。
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

version=$(awk -F '"' '/^version = / { print $2; exit }' app/Cargo.toml)
if [[ -z "$version" ]]; then
    echo "无法从 app/Cargo.toml 读到版本号" >&2
    exit 1
fi

arch=$(dpkg --print-architecture)

echo "构建 reminder-desktop ${version} (${arch})"
cargo build --release -p reminder-desktop
built="target/release/reminder-desktop"
if [[ ! -f "$built" ]]; then
    echo "没有找到 $built" >&2
    exit 1
fi
echo "运行 --check"
"$built" --check

# 依赖清单：只列本二进制直接 NEEDED 的那一层对应的 Debian 包，
# 其余（libexpat / libpng / brotli / zlib…）由 apt 沿依赖闭包自动装上。
# t64 过渡后的系统（Ubuntu 24.04+）由 libasound2t64 Provides: libasound2 满足。
# 不写版本号：本地构建的包面向近几年的桌面发行版，版本闸门只会让包装不上。
# 下面的断言兜住「以后新增了动态库却忘了改清单」：多出来的 soname 直接报错。
declared="libasound2 libc6 libfontconfig1 libfreetype6"
allowed_sonames="libasound.so.2 libc.so.6 libm.so.6 libgcc_s.so.1 libfontconfig.so.1 libfreetype.so.6 libexpat.so.1 libbrotlidec.so.1 libbrotlicommon.so.1 libbz2.so.1.0 libpng16.so.16 libz.so.1"
while read -r soname; do
    [[ -z "$soname" ]] && continue
    if ! grep -qw "$soname" <<<"$allowed_sonames"; then
        echo "出现未登记的动态依赖：$soname，请更新 packaging/deb.sh 的依赖清单" >&2
        exit 1
    fi
done < <(ldd "$built" | awk '/=> \// {print $1}' | sort -u)
for soname in libasound.so.2 libc.so.6 libfontconfig.so.1 libfreetype.so.6; do
    ldd "$built" | grep -q "$soname" || {
        echo "二进制不再链接 $soname，依赖清单需要更新" >&2
        exit 1
    }
done
depends=$(echo "$declared" | tr ' ' ',' | sed 's/,/, /g')

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

install -Dm755 "$built" "$stage/usr/bin/reminder-desktop"
install -Dm644 app/assets/icon-128.png \
    "$stage/usr/share/icons/hicolor/128x128/apps/reminder-desktop.png"
mkdir -p "$stage/usr/share/applications" "$stage/DEBIAN"

cat > "$stage/usr/share/applications/reminder-desktop.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=桌面提醒
Comment=跨平台桌面提醒：延迟、指定时间与 Cron 触发
Exec=reminder-desktop
Icon=reminder-desktop
Terminal=false
Categories=Utility;Office;
StartupNotify=false
DESKTOP

installed_size=$(du -sk "$stage/usr" | cut -f1)
cat > "$stage/DEBIAN/control" <<CONTROL
Package: reminder-desktop
Version: ${version}
Architecture: ${arch}
Maintainer: zhengmingliang <mpro@vip.qq.com>
Depends: ${depends}
Installed-Size: ${installed_size}
Section: utils
Priority: optional
Description: 跨平台桌面提醒
 不打包浏览器与运行时的原生提醒程序：延迟、指定时间与 Cron 触发，
 弹窗、铃声、托盘、开机自启，数据在本机 JSON 文件，可导入导出 JSON 与 .ics。
CONTROL

mkdir -p dist
out="dist/reminder-desktop_${version}_${arch}.deb"
rm -f "$out" "$out.sha256"
dpkg-deb --build --root-owner-group "$stage" "$out"

digest=$(sha256sum "$out" | cut -d' ' -f1)
echo "${digest}  $(basename "$out")" > "$out.sha256"

echo "已打包：$out"

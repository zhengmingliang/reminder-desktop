#!/usr/bin/env bash
# 打出 .rpm 安装包。用法：./packaging/linux-rpm.sh [版本号,可带 v 前缀] [已构建的二进制路径]
# 不传版本号时取 app/Cargo.toml 里的 version。文件在 dist/。
# 第二个参数用于补打历史版本：直接打包已有的 Linux 二进制，可在不重编的情况下
# 配合 RPM_ARCH=x86_64|aarch64 在任意 Linux 主机上生成对应架构的 RPM。
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

version="${1:-}"
if [[ -z "$version" ]]; then
    version=$(awk -F '"' '/^version = / { print $2; exit }' app/Cargo.toml)
fi
version="${version#v}"
if [[ -z "$version" ]]; then
    echo "读不到版本号" >&2
    exit 1
fi

binary="${2:-}"
arch_source="${RPM_ARCH:-$(uname -m)}"
case "$arch_source" in
    x86_64 | amd64) rpm_arch=x86_64 ;;
    aarch64 | arm64) rpm_arch=aarch64 ;;
    *)
        echo "不支持的架构:$arch_source" >&2
        exit 1
        ;;
esac

if [[ -z "$binary" ]]; then
    echo "构建 reminder-desktop $version"
    cargo build --release -p reminder-desktop
    binary="$root/target/release/reminder-desktop"
fi
if [[ ! -f "$binary" ]]; then
    echo "没有找到 $binary" >&2
    exit 1
fi
if [[ -z "${2:-}" ]]; then
    echo "运行 --check"
    "$binary" --check
fi

if ! command -v rpmbuild >/dev/null 2>&1; then
    echo "没找到 rpmbuild：Debian/Ubuntu 安装 rpm，Fedora/RHEL 安装 rpm-build" >&2
    exit 1
fi

icon="$root/app/assets/icon-128.png"
if [[ ! -f "$icon" ]]; then
    echo "没有找到图标 $icon" >&2
    exit 1
fi

name="reminder-desktop-${version}-1.${rpm_arch}"
package="$root/dist/${name}.rpm"
checksum="$package.sha256"

top=$(mktemp -d)
trap 'rm -rf "$top"' EXIT
mkdir -p "$top/BUILD" "$top/BUILDROOT" "$top/RPMS" "$top/SOURCES" "$top/SPECS" "$top/SRPMS"

desktop="$top/reminder-desktop.desktop"
cat >"$desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=桌面提醒
Name[en]=Reminder Desktop
Comment=跨平台桌面提醒
Exec=reminder-desktop
Icon=reminder-desktop
Terminal=false
Categories=Utility;
EOF

cat >"$top/SPECS/reminder-desktop.spec" <<EOF
Name: reminder-desktop
Version: ${version}
Release: 1
Summary: Cross-platform desktop reminder
License: MIT
BuildArch: ${rpm_arch}
AutoReqProv: no
Requires: glibc, fontconfig, freetype, alsa-lib, libgcc
%description
Cross-platform desktop reminder with delay, fixed-time and Cron triggers,
popup window, sound, tray icon, autostart and local JSON storage.
%install
install -Dm755 "${binary}" "%{buildroot}/usr/bin/reminder-desktop"
install -Dm644 "${icon}" "%{buildroot}/usr/share/icons/hicolor/128x128/apps/reminder-desktop.png"
install -Dm644 "${desktop}" "%{buildroot}/usr/share/applications/reminder-desktop.desktop"
%files
/usr/bin/reminder-desktop
/usr/share/icons/hicolor/128x128/apps/reminder-desktop.png
/usr/share/applications/reminder-desktop.desktop
EOF

mkdir -p "$root/dist"
rm -f "$package" "$checksum"
rpmbuild --define "_topdir $top" --target "$rpm_arch" -bb "$top/SPECS/reminder-desktop.spec"
built=$(find "$top/RPMS" -type f -name '*.rpm' -print -quit)
if [[ -z "$built" || ! -f "$built" ]]; then
    echo "rpmbuild 没有产出 rpm" >&2
    exit 1
fi
cp "$built" "$package"

if command -v sha256sum >/dev/null 2>&1; then
    (cd "$root/dist" && sha256sum "$(basename "$package")") >"$checksum"
else
    python3 - "$package" "$checksum" <<'PY'
import hashlib
import os
import sys

archive, checksum = sys.argv[1:]
digest = hashlib.sha256(open(archive, "rb").read()).hexdigest()
open(checksum, "w", encoding="utf-8").write(
    f"{digest}  {os.path.basename(archive)}\n"
)
PY
fi
cat "$checksum"

if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    {
        echo "archive=dist/${name}.rpm"
        echo "sha=dist/${name}.rpm.sha256"
        echo "label=$name"
    } >>"$GITHUB_OUTPUT"
fi

echo "已打包:$package"

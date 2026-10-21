#!/usr/bin/env bash
# 打出 .deb 安装包。用法:./packaging/linux-deb.sh [版本号,可带 v 前缀]
# 不传版本号时取 app/Cargo.toml 里的 version。文件在 dist/。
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

case "$(uname -m)" in
    x86_64 | amd64) deb_arch=amd64 ;;
    aarch64 | arm64) deb_arch=arm64 ;;
    *)
        echo "不支持的架构:$(uname -m)" >&2
        exit 1
        ;;
esac

name="reminder-desktop_${version}_${deb_arch}"
package="$root/dist/${name}.deb"
checksum="$package.sha256"

echo "构建 reminder-desktop $version"
cargo build --release -p reminder-desktop

built="target/release/reminder-desktop"
if [[ ! -f "$built" ]]; then
    echo "没有找到 $built" >&2
    exit 1
fi

echo "运行 --check"
"$built" --check

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
chmod 755 "$stage"

install -Dm755 "$built" "$stage/usr/bin/reminder-desktop"
install -Dm644 app/assets/icon-128.png \
    "$stage/usr/share/icons/hicolor/128x128/apps/reminder-desktop.png"

install -Dm644 /dev/stdin "$stage/usr/share/applications/reminder-desktop.desktop" <<'EOF'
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

mkdir -p "$stage/DEBIAN"
cat >"$stage/DEBIAN/control" <<EOF
Package: reminder-desktop
Version: $version
Section: utils
Priority: optional
Architecture: $deb_arch
Depends: libfontconfig1, libasound2, libxkbcommon0, libxcb1
Maintainer: reminder-desktop developers
Description: 跨平台桌面提醒
 支持延迟提醒、定时提醒和 Cron 周期提醒。
EOF

mkdir -p "$root/dist"
rm -f "$package" "$checksum"
dpkg-deb --build --root-owner-group "$stage" "$package"

if command -v sha256sum >/dev/null 2>&1; then
    (cd "$root/dist" && sha256sum "${name}.deb") >"$checksum"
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

# 用仓库内的相对路径,上传动作才认得。
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    {
        echo "archive=dist/${name}.deb"
        echo "sha=dist/${name}.deb.sha256"
        echo "label=$name"
    } >>"$GITHUB_OUTPUT"
fi

echo "已打包:$package"

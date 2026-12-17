#!/usr/bin/env bash
# 打出 NSIS 安装程序(.exe)。用法:./packaging/windows-installer.sh [版本号,可带 v 前缀]
# 不传版本号时取 app/Cargo.toml 里的 version。文件在 dist/。只能在 Windows 的 bash(Git Bash)里跑。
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

# 产物架构以 rustc 的 host triple 为准：Windows 11 ARM runner 里的 Git Bash
# 可能仍是 x64 进程，PROCESSOR_ARCHITECTURE / uname -m 会误报成 x86_64。
rust_host=$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')
case "$rust_host" in
    x86_64-*) win_arch=x86_64 ;;
    aarch64-*) win_arch=aarch64 ;;
    *)
        host_arch="${PROCESSOR_ARCHITECTURE:-$(uname -m)}"
        case "$host_arch" in
            AMD64|x86_64|amd64) win_arch=x86_64 ;;
            ARM64|arm64|aarch64) win_arch=aarch64 ;;
            *)
                echo "不支持的架构:$host_arch" >&2
                exit 1
                ;;
        esac
        ;;
esac

name="reminder-desktop-${version}-windows-${win_arch}-setup"
installer="$root/dist/${name}.exe"
checksum="$installer.sha256"

echo "构建 reminder-desktop $version"
cargo build --release -p reminder-desktop

built="target/release/reminder-desktop.exe"
if [[ ! -f "$built" ]]; then
    echo "没有找到 $built" >&2
    exit 1
fi

echo "运行 --check"
"./$built" --check

makensis=""
for candidate in makensis "/c/Program Files (x86)/NSIS/makensis.exe" "/c/Program Files/NSIS/makensis.exe"; do
    if command -v "$candidate" >/dev/null 2>&1; then
        makensis="$candidate"
        break
    fi
done
if [[ -z "$makensis" ]]; then
    echo "没找到 makensis,用 choco 装 nsis"
    choco install nsis -y --no-progress
    makensis=makensis
fi

# makensis 对没有 BOM 的脚本按系统 ANSI 代码页读,英文系统上中文会变成乱码。
# 复制一份带 UTF-8 BOM 的脚本再编译。
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
nsi_bom="$stage/installer.nsi"
printf '\xef\xbb\xbf' >"$nsi_bom"
cat packaging/windows-installer.nsi >>"$nsi_bom"
cp packaging/icons/icon.ico "$stage/windows-installer.ico"

mkdir -p "$root/dist"
rm -f "$installer" "$checksum"
"$makensis" \
    -DVERSION="$version" \
    -DAPP_EXE="$(cygpath -w "$root/$built")" \
    -DOUT_FILE="$(cygpath -w "$installer")" \
    "$(cygpath -w "$nsi_bom")"

if [[ ! -f "$installer" ]]; then
    echo "makensis 没有产出 $installer" >&2
    exit 1
fi

python - "$installer" "$checksum" <<'PY'
import hashlib
import os
import sys

archive, checksum = sys.argv[1:]
digest = hashlib.sha256(open(archive, "rb").read()).hexdigest()
line = f"{digest}  {os.path.basename(archive)}\n"
open(checksum, "w", encoding="utf-8").write(line)
print(line, end="")
PY

# 用仓库内的相对路径,上传动作才认得。
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    {
        echo "archive=dist/${name}.exe"
        echo "sha=dist/${name}.exe.sha256"
        echo "label=$name"
    } >>"$GITHUB_OUTPUT"
fi

echo "已打包:$installer"

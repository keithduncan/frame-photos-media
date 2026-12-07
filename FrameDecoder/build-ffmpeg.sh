#!/bin/bash
# Build the replaceable LGPL libraries and two private frontend entry points.
set -euo pipefail
if [[ $# != 2 ]]; then
    echo 'Usage: build-ffmpeg.sh /absolute/path/to/work /absolute/path/to/hardware' >&2
    exit 2
fi
work="$1"
hardware="$2"
sources="$(cd "$(dirname "$0")" && pwd)"
version=7.1.6
checksum=d1406dea139dba8b99409d78222272fe25fe30cc5dad7e11c70874f45e4ed17f
base="ffmpeg-$version"
url="https://ffmpeg.org/releases/$base.tar.xz"
archive="$work/$base.tar.xz"
build="$work/$base-build"
prefix="$work/$base-install"
mkdir -p "$work" "$build" "$prefix" "$hardware"
verify_archive() {
    local digest
    digest="$(shasum -a 256 "$1")"
    test "${digest%% *}" = "$checksum"
}
if ! verify_archive "$archive" 2>/dev/null; then
    download="$(mktemp "$work/download.XXXXXX")"
    trap 'rm -f "$download"' EXIT
    curl -fL --retry 2 "$url" -o "$download"
    verify_archive "$download"
    mv -f "$download" "$archive"
fi
if [[ ! -f "$work/$base/configure" ]]; then
    tar -xf "$archive" -C "$work"
fi
if [[ ! -f "$work/$base/.frame-media-configure" ]]; then
    # Zig exposes the legacy glibc symbol even when its sysctl header is absent.
    patch -d "$work/$base" -p1 < "$sources/$base-zig-sysctl.patch" >&2
    touch "$work/$base/.frame-media-configure"
fi

cc="${CC_aarch64_unknown_linux_gnu:-cc}"
ar="${AR_aarch64_unknown_linux_gnu:-ar}"
objcopy="${FRAME_MEDIA_OBJCOPY:-}"
if [[ -z "$objcopy" ]]; then
    objcopy="$(command -v llvm-objcopy || command -v objcopy || true)"
    if [[ -z "$objcopy" && -x /opt/homebrew/opt/llvm/bin/llvm-objcopy ]]; then
        objcopy=/opt/homebrew/opt/llvm/bin/llvm-objcopy
    fi
fi
test -n "$objcopy" || { echo 'Install llvm-objcopy or GNU objcopy to link the Frame media frontends.' >&2; exit 1; }
export FRAME_MEDIA_OBJCOPY="$objcopy"
export FRAME_MEDIA_MAKEFILE="$sources/fftools.mk"
if [[ "$(uname -s)" = Darwin ]]; then
    FRAME_MEDIA_ZIG="${FRAME_PHOTOS_PACKAGE_ZIG:-$(command -v zig)}"
    test -n "$FRAME_MEDIA_ZIG" || { echo 'Install Zig to link the ARM64 frontend objects on macOS.' >&2; exit 1; }
    export FRAME_MEDIA_ZIG
fi

options=(
    --prefix="$prefix" --arch=aarch64 --target-os=linux --enable-cross-compile
    --cc="$cc" --ar="$ar" --nm=false --disable-stripping
    --disable-autodetect --disable-debug --disable-doc --disable-static
    --enable-shared --enable-pic --disable-ffplay --disable-avdevice --disable-postproc
    --disable-muxers --enable-muxer=rawvideo,pcm_s16le,null
    --disable-encoders --enable-encoder=rawvideo,pcm_s16le,wrapped_avframe
)
cd "$build"
# The Mac packaging script generates a fresh compiler wrapper per invocation.
# Compare the effective configuration without these temporary wrapper paths.
stamp() {
    printf '%s\n' "${options[@]}" | awk '!/^--(cc|ar)=/'
    shasum -a 256 "$sources/$base-zig-sysctl.patch" | awk '{print $1}'
}
if [[ ! -f ffbuild/config.mak ]] || ! cmp -s .frame-media-config <(stamp); then
    "$work/$base/configure" "${options[@]}" >&2
    stamp > .frame-media-config
else
    # Command-line overrides below point make at this invocation's wrappers.
    test -f config.h
fi
make -j "${FRAME_MEDIA_JOBS:-6}" CC="$cc" AS="$cc" LD="$cc" DEPCC="$cc" AR="$ar" \
    -f Makefile -f "$FRAME_MEDIA_MAKEFILE" \
    install-libs install-headers frame-media-transcode.o frame-media-probe.o >&2
"$ar" rcs "$prefix/lib/libframe_media_frontends.a" frame-media-transcode.o frame-media-probe.o
for name in avcodec avfilter avformat avutil swresample swscale; do
    major="$(sed -En "s/^#define LIB$(printf '%s' "$name" | tr '[:lower:]' '[:upper:]')_VERSION_MAJOR[[:space:]]+([0-9]+).*/\1/p" \
        "$prefix/include/lib$name/version"*.h)"
    test -n "$major"
    library="$hardware/lib$name.so.$major"
    install -m 755 "$prefix/lib/lib$name.so.$major" "$library"
    "$objcopy" --strip-unneeded "$library"
done
{
    printf '\nFFmpeg %s (LGPL 2.1 or later)\n%s\n' "$version" "$url"
    printf 'SHA-256 %s\n' "$checksum"
    printf 'Build recipe: FrameDecoder/build-ffmpeg.sh and FrameDecoder/fftools.mk\n'
    printf 'Source patch: FrameDecoder/ffmpeg-%s-zig-sysctl.patch\n' "$version"
    printf '%s\n' 'Corresponding source: https://github.com/keithduncan/frame-photos-media/releases/tag/v0.1.2'
    printf 'The media module dynamically links these replaceable libraries.\n'
    printf 'The helper embeds the unmodified LGPL frontend objects with isolated entry points.\n\n'
    cat "$work/$base/COPYING.LGPLv2.1"
} >> "$hardware/NOTICES.txt"
printf '%s\n' "$prefix/lib"

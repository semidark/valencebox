#!/bin/sh
# Build qemu-system-* from upstream source for the CURRENT host platform.
# Each OS builds its own binary natively (Linux via Docker for static deps,
# macOS natively with Homebrew deps, Windows natively via build-qemu.ps1 —
# this script refuses win32). No cross-compiling.
#
# The QEMU version is pinned in scripts/qemu.version and the tarball hash in
# scripts/qemu.sha256; both are verified before building. ValenceBox never
# falls back to a system QEMU: this build is the only QEMU the app will use.
#
# Prerequisites: docker (linux), brew (darwin), ~8 GB disk per build, network.
#
# Usage:
#   ./scripts/build-qemu.sh              # build for the current host platform
#   ./scripts/build-qemu.sh linux        # build for a specific platform
#
# Output goes to stage/resources/qemu/<platform>/ (qemu-system-*, qemu-img,
# pc-bios/, MANIFEST.json).
#
# Builds are cached in build/qemu/ at repo root. Re-run to rebuild
# (or delete build/qemu/ to force a clean build).

set -e
# Resolve the script dir BEFORE cd, so a relative $0 (e.g. `bash
# ../scripts/build-qemu.sh` from any directory) is evaluated against the caller's
# directory, not the repo root.
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "${SCRIPT_DIR}/.."

PINNED_QEMU_VERSION="$(tr -d '[:space:]' < "${SCRIPT_DIR}/qemu.version")"
if [ -n "${QEMU_VERSION:-}" ] && [ "$QEMU_VERSION" != "$PINNED_QEMU_VERSION" ]; then
    echo "ERROR: QEMU_VERSION env (${QEMU_VERSION}) differs from the pin in scripts/qemu.version (${PINNED_QEMU_VERSION})."
    echo "       Edit scripts/qemu.version + scripts/qemu.sha256 to change the version — there is one source of truth."
    exit 1
fi
QEMU_VERSION="${PINNED_QEMU_VERSION}"
QEMU_TARBALL="qemu-${QEMU_VERSION}.tar.xz"
QEMU_URL="https://download.qemu.org/${QEMU_TARBALL}"
JOBS="${JOBS:-$(nproc 2>/dev/null || echo 4)}"
BUILD_DIR="build/qemu"
RESOURCE_DIR="stage/resources/qemu"

# Default target list matches what selectGuest() can auto-select: x86_64 on
# every host (Linux ARM64 still runs x86_64 guests until selectGuest learns
# about Linux ARM hosts). The darwin recipe builds both targets because
# Apple Silicon uses the aarch64 guest. Set TARGET_LIST explicitly to stage
# qemu-system-aarch64 for an explicitly configured aarch64 guest.
TARGET_LIST_EXPLICIT="${TARGET_LIST:-}"
if [ -z "${TARGET_LIST:-}" ]; then
    TARGET_LIST="x86_64-softmmu"
fi

TARGET="${1:-$(uname -s | tr '[:upper:]' '[:lower:]')}"

hash_file() {
    # sha256sum on Linux, shasum -a 256 on macOS.
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    else
        ( cd "$(dirname "$1")" && shasum -a 256 "$(basename "$1")" ) | cut -d' ' -f1
    fi
}

verify_sha256() {
    local f="$1" name expected actual
    name="$(basename "$f")"
    expected="$(awk -v n="$name" '$2 == n { print $1 }' "${SCRIPT_DIR}/qemu.sha256" | head -1)"
    if [ -z "$expected" ]; then
        echo "ERROR: no sha256 pinned for ${name} in scripts/qemu.sha256"
        exit 1
    fi
    actual="$(hash_file "$f")"
    if [ "$actual" != "$expected" ]; then
        echo "ERROR: sha256 mismatch for ${name}"
        echo "  expected: ${expected}"
        echo "  actual:   ${actual}"
        rm -f "$f"
        exit 1
    fi
    echo "==> sha256 verified: ${name}"
}

emit_manifest() {
    # emit_manifest <platform> <target-list> <bin...> — writes MANIFEST.json
    # recording build provenance for the staged files.
    local platform="$1" targets="$2"
    shift 2
    local out="${RESOURCE_DIR}/${platform}/MANIFEST.json"
    {
        echo "{"
        echo "  \"qemuVersion\": \"${QEMU_VERSION}\","
        echo "  \"tarballSha256\": \"$(hash_file "${BUILD_DIR}/${QEMU_TARBALL}")\","
        echo "  \"targetList\": \"${targets}\","
        echo "  \"builtAt\": \"$(date -u +%Y-%m-%dT%H:%M:%SZ)\","
        echo "  \"binaries\": {"
        local first=1 b
        for b in "$@"; do
            [ -f "${RESOURCE_DIR}/${platform}/${b}" ] || continue
            [ "$first" -eq 0 ] && echo ","
            first=0
            printf '    "%s": "%s"' "$b" "$(hash_file "${RESOURCE_DIR}/${platform}/${b}")"
        done
        echo ""
        echo "  }"
        echo "}"
    } > "$out"
    echo "=> ${out}"
}

fetch_url() {
    # fetch_url <url> <dest> — wget if present, curl otherwise (macOS lacks wget).
    if command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1"
    else
        curl -sL -o "$2" "$1"
    fi
}

fetch_qemu() {
    mkdir -p "${BUILD_DIR}"
    if [ ! -f "${BUILD_DIR}/${QEMU_TARBALL}" ]; then
        echo "==> fetching QEMU ${QEMU_VERSION}"
        fetch_url "${QEMU_URL}" "${BUILD_DIR}/${QEMU_TARBALL}"
    fi
    # Verify cached tarballs too — a poisoned cache must never build.
    verify_sha256 "${BUILD_DIR}/${QEMU_TARBALL}"
    if [ ! -d "${BUILD_DIR}/qemu-${QEMU_VERSION}" ]; then
        echo "==> extracting"
        tar -xf "${BUILD_DIR}/${QEMU_TARBALL}" -C "${BUILD_DIR}"
    fi
}

fetch_libslirp() {
    # Pre-fetch on the host: in-container HTTPS to gitlab.freedesktop.org can
    # fail behind corporate TLS-intercepting proxies.
    if [ ! -f "${BUILD_DIR}/libslirp-v4.8.0.tar.gz" ]; then
        echo "==> fetching libslirp v4.8.0"
        fetch_url \
            "https://gitlab.freedesktop.org/slirp/libslirp/-/archive/v4.8.0/libslirp-v4.8.0.tar.gz" \
            "${BUILD_DIR}/libslirp-v4.8.0.tar.gz"
    fi
    verify_sha256 "${BUILD_DIR}/libslirp-v4.8.0.tar.gz"
}

install_bin() {
    local platform="$1"
    local src="$2"
    local name="${3:-$(basename "$src")}"
    mkdir -p "${RESOURCE_DIR}/${platform}"
    cp "${src}" "${RESOURCE_DIR}/${platform}/${name}"
    chmod 755 "${RESOURCE_DIR}/${platform}/${name}"
    echo "=> ${RESOURCE_DIR}/${platform}/${name} ($(du -h "${RESOURCE_DIR}/${platform}/${name}" | cut -f1))"
}

clean_stage() {
    # Remove previously staged files before staging a new build, so stale
    # binaries or firmware from an older version/target-set can never leak
    # into the new MANIFEST.json or pc-bios/.
    local dir="${RESOURCE_DIR}/$1"
    mkdir -p "${dir}"
    rm -rf "${dir}/pc-bios" "${dir}/lib"
    rm -f "${dir}"/qemu-system-* "${dir}/qemu-img" "${dir}/MANIFEST.json"
}

build_linux() {
    echo "==> building for linux (static, with KVM support)"
    fetch_qemu
    fetch_libslirp

    # Build inside a Debian bookworm container with static deps.
    # The heredoc is NOT quoted so shell expands ${QEMU_VERSION} (and
    # ${TARGET_LIST}) before shipping to docker build.
docker build \
        -f - \
        -t "valencebox-qemu-linux:${QEMU_VERSION}" \
        --build-arg "QEMU_VERSION=${QEMU_VERSION}" \
        --build-arg "JOBS=${JOBS}" \
        --build-arg "TARGET_LIST=${TARGET_LIST}" \
        "${BUILD_DIR}" << DOCKERFILE
FROM alpine:3.20 AS build

ARG QEMU_VERSION
ARG JOBS
ARG TARGET_LIST

RUN apk add --no-cache \
        autoconf \
        automake \
        bash \
        curl \
        dtc \
        file \
        gcc \
        g++ \
        git \
        glib-dev \
        glib-static \
        libtool \
        linux-headers \
        make \
        meson \
        musl-dev \
        ncurses-static \
        ninja \
        pixman-dev \
        pixman-static \
        pkgconfig \
        util-linux-dev \
        util-linux-static \
        zlib-dev \
        zlib-static \
        zstd-static \
        zstd-dev

# Build static libslirp (not in Alpine repos).
# Tarball is pre-fetched by fetch_libslirp() on the host into ${BUILD_DIR};
# in-container curl of the HTTPS URL is unreliable behind corporate TLS proxies.
WORKDIR /src
COPY "libslirp-v4.8.0.tar.gz" .
RUN tar -xzf "libslirp-v4.8.0.tar.gz" && \
    cd libslirp-v4.8.0 && \
    meson setup build --default-library static --buildtype release -Dprefix=/usr && \
    ninja -C build install

COPY "qemu-\${QEMU_VERSION}.tar.xz" .
RUN tar -xf "qemu-\${QEMU_VERSION}.tar.xz"

WORKDIR /src/build
RUN /src/qemu-\${QEMU_VERSION}/configure \
    --target-list="\${TARGET_LIST}" \
    --enable-kvm \
    --enable-slirp \
    --enable-zstd \
    --disable-bzip2 \
    --disable-docs \
    --disable-gcrypt \
    --disable-gnutls \
    --disable-nettle \
    --disable-werror \
    --static

RUN make -j"\${JOBS}"

RUN for f in /src/build/qemu-system-* /src/build/qemu-img; do \
        [ -f "\$f" ] || continue; \
        file "\$f" | grep -q -E "statically linked|static-pie" || { echo "NOT STATIC: \$f"; exit 1; }; \
    done

FROM alpine:3.20
COPY --from=build /src/build/qemu-system-* /
COPY --from=build /src/build/qemu-img /
COPY --from=build /src/qemu-${QEMU_VERSION}/pc-bios/bios-256k.bin /
COPY --from=build /src/qemu-${QEMU_VERSION}/pc-bios/bios-microvm.bin /
COPY --from=build /src/qemu-${QEMU_VERSION}/pc-bios/vgabios-stdvga.bin /
COPY --from=build /src/qemu-${QEMU_VERSION}/pc-bios/linuxboot_dma.bin /
# Needed for -machine pc (virtio-pci devices)
COPY --from=build /src/qemu-${QEMU_VERSION}/pc-bios/efi-virtio.rom /
COPY --from=build /src/qemu-${QEMU_VERSION}/pc-bios/kvmvapic.bin /
DOCKERFILE

    # Extract the binary + firmware from the image
    local tmpd
    tmpd="$(mktemp -d)"
    docker rm -f valencebox-qemu-extract 2>/dev/null || true
    docker create --name valencebox-qemu-extract "valencebox-qemu-linux:${QEMU_VERSION}" >/dev/null
    for _bin in $(docker export valencebox-qemu-extract | tar -t 2>/dev/null | grep '^qemu-system-' || true); do
        docker cp "valencebox-qemu-extract:/${_bin}" "${tmpd}/${_bin}"
    done
    docker cp valencebox-qemu-extract:/qemu-img "${tmpd}/qemu-img" 2>/dev/null || true
    # Also copy firmware blobs
    mkdir -p "${tmpd}/pc-bios"
    docker cp valencebox-qemu-extract:/bios-256k.bin "${tmpd}/pc-bios/" 2>/dev/null || true
    docker cp valencebox-qemu-extract:/bios-microvm.bin "${tmpd}/pc-bios/" 2>/dev/null || true
    docker cp valencebox-qemu-extract:/vgabios-stdvga.bin "${tmpd}/pc-bios/" 2>/dev/null || true
    docker cp valencebox-qemu-extract:/linuxboot_dma.bin "${tmpd}/pc-bios/" 2>/dev/null || true
    docker cp valencebox-qemu-extract:/efi-virtio.rom "${tmpd}/pc-bios/" 2>/dev/null || true
    docker cp valencebox-qemu-extract:/kvmvapic.bin "${tmpd}/pc-bios/" 2>/dev/null || true
    docker rm valencebox-qemu-extract >/dev/null

    # Stage into a clean directory, then verify static linkage
    clean_stage linux
    for _bin in "${tmpd}"/qemu-system-* "${tmpd}/qemu-img"; do
        [ -f "$_bin" ] || continue
        file "$_bin"
        ldd "$_bin" 2>&1 | head -5 || true
        install_bin "linux" "$_bin"
    done

    if [ -d "${tmpd}/pc-bios" ]; then
        cp -r "${tmpd}/pc-bios" "${RESOURCE_DIR}/linux/"
    fi

    local staged_bins
    # || true: ls exits non-zero when qemu-img is absent, which under set -e
    # would abort the script after a successful build, before the manifest.
    staged_bins="$(cd "${RESOURCE_DIR}/linux" && { ls qemu-system-* qemu-img 2>/dev/null || true; })"
    emit_manifest linux "${TARGET_LIST}" ${staged_bins}

    rm -rf "${tmpd}"
    echo "==> linux build done"
}

build_darwin() {
    # Apple Silicon guests are aarch64, Intel Macs are x86_64; without an
    # explicit TARGET_LIST, build both so one staged dir serves any Mac.
    if [ -z "${TARGET_LIST_EXPLICIT}" ]; then
        TARGET_LIST="x86_64-softmmu,aarch64-softmmu"
    fi
    echo "==> building for darwin (macOS, target list: ${TARGET_LIST})"

    fetch_qemu

    # Prerequisites: brew install on the build machine only (not a runtime dep)
    if ! command -v meson >/dev/null 2>&1; then echo "==> installing meson"; brew install meson; fi
    if ! command -v ninja >/dev/null 2>&1; then echo "==> installing ninja"; brew install ninja; fi
    if ! command -v pkg-config >/dev/null 2>&1; then echo "==> installing pkg-config"; brew install pkg-config; fi
    # H-38: libslirp/zstd are required by --enable-slirp/--enable-zstd below;
    # without them configure fails deep into the build (or silently degrades).
    for pkg in pixman glib libslirp zstd; do
        brew list "$pkg" >/dev/null 2>&1 || { echo "==> installing $pkg"; brew install "$pkg"; }
    done

    local jobs
    jobs="$(sysctl -n hw.logicalcpu 2>/dev/null || echo 4)"
    local src_dir="${BUILD_DIR}/qemu-${QEMU_VERSION}"
    local build_dir="${src_dir}/build"
    local out_dir="${RESOURCE_DIR}/darwin"

    rm -rf "${build_dir}"
    mkdir -p "${build_dir}"

    echo "==> configuring QEMU (${TARGET_LIST}, slirp, zstd, hvf)"
    # -Dpvg=disabled: QEMU 11.1.4's apple-gfx device (ParavirtualizedGraphics,
    # macOS-guest GPU passthrough) fails to compile against the macOS 27 SDK
    # (PGTask_t et al. obsoleted in macOS 27.0). PVG is irrelevant for
    # ValenceBox's headless Linux guests. See RESULTS-macos.md F-M2.
    (
        cd "${build_dir}"
        ../configure \
            --target-list="${TARGET_LIST}" \
            --enable-slirp \
            --enable-zstd \
            --enable-hvf \
            --disable-cocoa \
            --disable-docs \
            --disable-gcrypt \
            --disable-gnutls \
            --disable-nettle \
            --disable-werror \
            -Dpvg=disabled
    )

    echo "==> building all system targets (${jobs} jobs)"
    make -C "${build_dir}" -j"${jobs}"

    echo "==> building qemu-img"
    make -C "${build_dir}" -j"${jobs}" qemu-img

    # ── Stage output (clean: no stale files from previous builds) ──
    clean_stage darwin

    for bin in "${build_dir}"/qemu-system-*; do
        [ -f "$bin" ] || continue
        install_bin darwin "$bin"
    done

    cp "${build_dir}/qemu-img" "${out_dir}/"
    chmod 755 "${out_dir}/qemu-img"
    echo "=> ${out_dir}/qemu-img ($(du -h "${out_dir}/qemu-img" | cut -f1))"

    # Firmware blobs (same set that Linux build extracts)
    mkdir -p "${out_dir}/pc-bios"
    local fw fw_dir="${src_dir}/pc-bios"
    for f in bios-256k.bin bios-microvm.bin vgabios-stdvga.bin \
             linuxboot_dma.bin efi-virtio.rom kvmvapic.bin; do
        if [ -f "${fw_dir}/${f}" ]; then
            cp "${fw_dir}/${f}" "${out_dir}/pc-bios/"
        fi
    done
    echo "  firmware: $(ls "${out_dir}/pc-bios/" | wc -l) files in ${out_dir}/pc-bios/"

    # ── Bundle non-system dylibs ──
    local lib_dir="${out_dir}/lib"
    mkdir -p "${lib_dir}"

    # ── Bundle non-system dylibs ──
    echo "  bundling dylibs..."
    local deps_file="/tmp/qemu-darwin-deps-$$.txt"

    for binary in "${out_dir}"/qemu-system-* "${out_dir}/qemu-img"; do
        [ -f "$binary" ] || continue
        otool -L "$binary" 2>/dev/null | tail -n +2 | awk '{print $1}' > "$deps_file"
        while IFS= read -r dylib; do
            case "$dylib" in
                /usr/lib/*|/System/*|@rpath/*|@executable_path/*) continue ;;
            esac
            local name; name="$(basename "$dylib")"
            if [ ! -f "${lib_dir}/${name}" ]; then
                cp -n "$dylib" "${lib_dir}/" 2>/dev/null && echo "    dylib: ${name}"
            fi
            # H-38: Homebrew Cellar files are 0444; a copied dylib must be
            # writable before install_name_tool rewrites it further below.
            if [ -f "${lib_dir}/${name}" ]; then
                chmod u+w "${lib_dir}/${name}" 2>/dev/null || true
            fi
            install_name_tool -change "$dylib" "@executable_path/lib/${name}" "$binary" 2>/dev/null
        done < "$deps_file"
    done

    # Recursively fix dylib cross-dependencies (using temp file to avoid subshell issues)
    local changed=1
    while [ "$changed" -gt 0 ]; do
        changed=0
        for lib in "${lib_dir}"/*.dylib; do
            [ -f "$lib" ] || continue
            local libname; libname="$(basename "$lib")"
            otool -L "$lib" 2>/dev/null | tail -n +2 | awk '{print $1}' > "$deps_file"
            while IFS= read -r dep; do
                case "$dep" in
                    /usr/lib/*|/System/*|@rpath/*|@executable_path/*|@loader_path/*) continue ;;
                esac
                local depname; depname="$(basename "$dep")"
                [ "$depname" = "$libname" ] && continue
                if [ ! -f "${lib_dir}/${depname}" ]; then
                    cp -n "$dep" "${lib_dir}/" 2>/dev/null && echo "    dylib (transitive): ${depname}" && changed=$((changed + 1))
                fi
                # H-38: same read-only Cellar problem — install_name_tool below
                # rewrites $lib (and a later loop iteration rewrites the
                # freshly copied ${depname}), which fails on a 0444 file and
                # aborts the script under `set -e`.
                if [ -f "${lib_dir}/${depname}" ]; then
                    chmod u+w "${lib_dir}/${depname}" 2>/dev/null || true
                fi
                if [ -f "$lib" ]; then
                    chmod u+w "$lib" 2>/dev/null || true
                fi
                install_name_tool -change "$dep" "@loader_path/${depname}" "$lib" 2>/dev/null
            done < "$deps_file"
        done
    done
    rm -f "$deps_file"

    # ── Ad-hoc sign (install_name_tool invalidates code signatures on Apple Silicon) ──
    # Use HVF entitlement so qemu-system-aarch64 can use -accel hvf in dev mode.
    # The entitlement plist is checked into the repo next to this script.
    echo "  signing..."
    local entitlements
    entitlements="${SCRIPT_DIR}/hvf-entitlement.plist"
    for bin in "${out_dir}"/qemu-system-* "${out_dir}/qemu-img"; do
        [ -f "$bin" ] || continue
        # H-38: sign ALL qemu-system-* with the HVF entitlement — the old
        # check matched only the aarch64 name, so qemu-system-x86_64 (the
        # default target on Intel Macs) got a plain signature and could not
        # use -accel hvf in dev mode. qemu-img keeps the plain signature.
        case "$(basename "$bin")" in
            qemu-system-*)
                codesign --force --sign - --timestamp=none --entitlements "$entitlements" "$bin" 2>/dev/null ;;
            *)
                codesign --force --sign - --timestamp=none "$bin" 2>/dev/null ;;
        esac
    done
    for lib in "${lib_dir}"/*.dylib; do
        [ -f "$lib" ] && codesign --force --sign - --timestamp=none "$lib" 2>/dev/null
    done

    # ── Verify no Homebrew references in LC_LOAD_DYLIB entries ──
    # (LC_ID_DYLIB entries are allowed to point to the original brew path;
    # they have no effect on runtime loading — only LC_LOAD_DYLIB matters.)
    # otool -L output: line 1 = file path. For Mach-O EXECUTABLES (qemu-*),
    # line 2 onward is all LC_LOAD_DYLIB (executables carry no LC_ID_DYLIB),
    # so the leak scan uses `tail -n +2`; the old `+3` skipped the first
    # linked library and let Homebrew paths leak undetected (H-38). For
    # dylibs, line 2 is LC_ID_DYLIB (self-identity) and loads start at line
    # 3, so they keep `tail -n +3`.
    local cellar=""
    [ -d "/opt/homebrew" ] && cellar="/opt/homebrew"
    [ -z "$cellar" ] && [ -d "/usr/local/Cellar" ] && cellar="/usr/local/Cellar"
    local leak=0
    if [ -n "$cellar" ]; then
        for _bin in "${out_dir}"/qemu-system-* "${out_dir}/qemu-img"; do
            [ -f "$_bin" ] || continue
            otool -L "$_bin" 2>/dev/null | tail -n +2 | grep -q "$cellar" && leak=1
        done
        for lib in "${lib_dir}"/*.dylib; do
            [ -f "$lib" ] || continue
            otool -L "$lib" 2>/dev/null | tail -n +3 | grep -q "$cellar" && leak=1
        done
    fi
    if [ "$leak" -ne 0 ]; then
        echo "ERROR: Homebrew references remain in staged output (check otool -L for details)"
        exit 1
    fi

    echo "  bundled dylibs: $(ls "${lib_dir}/" 2>/dev/null | wc -l) files in ${lib_dir}/"
    echo "  verified: no Homebrew runtime references"

    local staged_bins
    staged_bins="$(cd "${out_dir}" && { ls qemu-system-* qemu-img 2>/dev/null || true; })"
    emit_manifest darwin "${TARGET_LIST}" ${staged_bins}

    echo "==> darwin build done"
}

build_win32() {
    echo "ERROR: the win32 QEMU build is a native Windows build."
    echo "       Run .\\scripts\\build-qemu.ps1 from a PowerShell on the Windows host."
    echo "       (No cross-compile: each OS builds its own binary.)"
    exit 1
}

case "${TARGET}" in
    linux)
        build_linux
        ;;
    darwin|macos)
        build_darwin
        ;;
    win32|windows)
        build_win32
        ;;
    *)
        echo "unknown target: ${TARGET}"
        echo "usage: $0 [linux|darwin]"
        exit 1
        ;;
esac

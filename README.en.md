# FFmpeg-Builds-Full

[简体中文](README.md) | [English](README.en.md)

A cross-platform FFmpeg build pipeline: every 3 days it builds upstream FFmpeg `master` (the same commit on all five platforms, four variants per platform — static/shared/debug/shared+debug) and publishes them through GitHub Releases.
All builds are **GPLv3 and redistributable** (non-free libraries such as fdk-aac are deliberately excluded) and everything is **compiled natively** — each platform builds on a runner of its own OS and CPU architecture. No cross-compiling, no Docker.

The whole pipeline is driven by this repository's **Rust driver program** (`FFmpeg-Builds-Full`, see `Cargo.toml` at the root): library recipes, source fetching, FFmpeg's configure orchestration, the deps cache and packaging/verification are all Rust code.

## Downloads

Every build ships **four variants**: static (default, no suffix), shared (`-shared`, executables plus shared libraries resolving sibling-wise in the same directory), debug (`-debug`, `-O0 -g3` full symbols) and shared+debug (`-shared-debug`, both shapes stacked). File names: `ffmpeg-<first-10-of-upstream-commit>-<platform>[-shared|-debug|-shared-debug].<ext>`, e.g. `ffmpeg-46f23be8b1-windows-x86_64.7z` (static) or `ffmpeg-46f23be8b1-linux-x86_64-shared.tar.xz`.

**Floating `latest` (stable links, script-friendly)**:

```
https://github.com/ChanTrail/FFmpeg-Builds-Full/releases/latest/download/ffmpeg-latest-<platform>[-shared|-debug|-shared-debug].<ext>
```

`<platform>`: `windows-x86_64`, `windows-arm64`, `linux-x86_64`, `linux-x86_64-legacy`, `linux-arm64`, `linux-arm64-legacy`, `macos-arm64`; Windows ships `.7z` (solid archive), the others `.tar.xz`. All four variants have their own latest links.

**Dated releases**: tagged `YYYYMMDD` (a same-day rebuild appends `-HHMM`), the newest 30 are kept (about 3 months). Every archive ships:

- `<archive>.sha256` — verify with `sha256sum -c` (macOS: `shasum -a 256 -c`); the build report lives inside the archive as `BUILDINFO.info` (every configure option plus the enabled/dropped libraries)

**Pre-release builds**: once a non-master branch's driver CI finishes successfully, an FFmpeg build of that branch starts automatically and ships as a pre-release tagged `<branch>-YYYYMMDD-HHMM` — `latest` is never touched.

**macOS**: ad-hoc signed, not notarized — run `xattr -dr com.apple.quarantine <extracted folder>` after downloading.

## Platforms & requirements

| Platform | File suffix | Build environment | Runtime requirement |
|:--|:--|:--|:--|
| Windows x86_64 | `-windows-x86_64.7z` | `windows-latest`, MSYS2 UCRT64 | Windows 10+ |
| Windows arm64 | `-windows-arm64.7z` | `windows-11-arm`, MSYS2 CLANGARM64 | Windows 11 ARM64 |
| Linux x86_64 | `-linux-x86_64.tar.xz` | `ubuntu-26.04` | x86-64-v3+ CPU (amd64v3 toolchain default output, ≈Haswell/2013+); fully static, no glibc requirement |
| Linux x86_64 legacy | `-linux-x86_64-legacy.tar.xz` | `ubuntu-24.04` | any x86-64 CPU (SSE2 baseline) + kernel ≥3.2 + any userland; verified on ubuntu 16.04 |
| Linux arm64 | `-linux-arm64.tar.xz` | `ubuntu-26.04-arm` | any arm64 Linux (fully static, no glibc requirement) |
| Linux arm64 legacy | `-linux-arm64-legacy.tar.xz` | `ubuntu-24.04-arm` | any ARMv8+ (verified under cortex-a53) + kernel ≥3.7 + any userland |
| macOS arm64 | `-macos-arm64.tar.xz` | `macos-latest` | macOS 14+ (Apple Silicon) |

How static the artifacts are: Windows and Linux ship **fully static** binaries (every dependency plus the runtime/glibc is linked in); macOS ships **all-static dependencies + system libraries dynamic** — Apple does not ship a static libSystem, so a fully static executable cannot exist on macOS (VideoToolbox/AVFoundation and friends are dynamic frameworks by nature). The `-shared` variants instead split the av libraries out as sibling .so/.dll files and owe the system libc: the legacy track needs glibc ≥2.34 (≈Ubuntu 22.04+ — use the static package on older userlands), and the latest track needs a glibc as new as or newer than its build distro (26.04).

### Platform features

| | Windows x86_64 | Windows arm64 | Linux x86_64 | Linux arm64 | macOS arm64 |
|:--|:--|:--|:--|:--|:--|
| TLS | GnuTLS (system cert store) | GnuTLS | GnuTLS | GnuTLS | Secure Transport (system keychain) |
| HW decode | D3D11VA / D3D12VA / DXVA2 / NVDEC / CUDA / QSV | D3D11VA / D3D12VA / DXVA2 / NVDEC / CUDA | VAAPI / VDPAU / NVDEC / CUDA / QSV / V4L2-M2M | VAAPI / VDPAU / NVDEC / CUDA / V4L2-M2M | VideoToolbox |
| HW encode | NVENC / AMF / QSV / MediaFoundation | NVENC / MediaFoundation | NVENC / AMF / VAAPI / QSV | NVENC / VAAPI | VideoToolbox / AudioToolbox |
| Device capture | gdigrab / ddagrab / dshow | gdigrab / ddagrab / dshow | xcbgrab / V4L2 / ALSA / PulseAudio / KMS | xcbgrab / V4L2 / ALSA / PulseAudio / KMS | AVFoundation |
| GPU filters | Vulkan / OpenCL / libplacebo | Vulkan / OpenCL / libplacebo | Vulkan / OpenCL / libplacebo | Vulkan / OpenCL / libplacebo | Vulkan / libplacebo / CoreImage (Metal) |
| Audio plugin hosts | LV2 / LADSPA | LV2 / LADSPA | LV2 / LADSPA | LV2 / LADSPA | LV2 / LADSPA |

The Linux `-legacy` build tracks share the exact feature set of their same-arch default tracks — the enabled libraries are identical; only the baseline generation differs. The default track rides the runner's newest toolchain (the amd64v3 archive's gcc on 26.04 defaults to `-march=x86-64-v3`), while `-legacy` pins the old baseline (SSE2 on x86_64, ARMv8.0 on arm64; the bundled AVX2/AVX-512 and other SIMD code paths all dispatch through cpuid at runtime, so old CPUs fall back to the C paths — verified under qemu64/cortex-a53 emulation). The glibc baked into the static variants declares kernel floors of ≥3.2 (x86_64) / ≥3.7 (arm64) via `.note.ABI-tag`, and owes nothing to the distro userland.

#### Per-architecture absences and why

Not every library lands on all five platforms — each absence is listed below; the reason is the same one noted in the `features/` and `sources/` manifests (an "Absent on" entry without an architecture means it is missing on every architecture of that OS):

| Library / feature | Absent on | Why |
|:--|:--|:--|
| AMF | Windows arm64, Linux arm64, macOS | AMD's proprietary SDK ships x86_64 only — no AMD GPU driver stack on ARM can load the runtime; AMD acceleration on Linux ARM is covered by VAAPI/Vulkan instead |
| QSV (libvpl) | Windows arm64, Linux arm64, macOS | Intel's oneVPL runtime is x86-only; ARM platforms have no Intel GPU driver |
| davs2 / xavs2 | Windows arm64, Linux arm64, macOS | Upstream's aarch64 assembly/intrinsics do not compile — effectively x86_64-only |
| SVT-JPEG-XS | Windows arm64, Linux arm64, macOS | Upstream implementation is bound to x86 SIMD — the whole library is absent on non-x86 |
| lcevcdec / uavs3d | Windows arm64 | Upstream ships linux-arm64 assembly support but no windows-arm64 port |
| OpenCL | macOS | Apple deprecated OpenCL.framework back in macOS 10.14 and it is not wired in; GPU compute is served by Vulkan (shim dispatch) instead |
| NVENC / NVDEC / CUVID / ffnvcodec | macOS | No NVIDIA GPU; the header recipes are also Windows+Linux only |
| VapourSynth | macOS | Upstream only produces a .dylib inside Python site-packages — a dead end both statically and at runtime |
| GnuTLS | macOS | TLS is served by the Secure Transport system-keychain backend |
| D3D11VA / D3D12VA / DXVA2 / MediaFoundation | Linux, macOS | Windows OS interfaces |
| VAAPI / VDPAU / V4L2-M2M / libdrm / ALSA / PulseAudio / xcb / libdc1394 | Windows, macOS | Linux kernel & system APIs |
| VideoToolbox / AudioToolbox / AVFoundation / CoreImage / Metal | Windows, Linux | macOS system frameworks |

## HDR support

HDR is a pipeline — the per-stage capabilities are listed below (✓ = all platforms):

### Codecs (all platforms)

| Stage | Capability |
|:--|:--|
| HEVC 10/12-bit encode | libx265 (`-DHIGH_BIT_DEPTH=ON`) — the HDR10 workhorse |
| AV1 10/12-bit encode | libaom; libsvtav1 for 10-bit |
| VP9 10-bit encode | libvpx profile 2 |
| Decode | dav1d / native HEVC / VP9 at every bit depth; hardware decode rides each platform's hwaccel (VideoToolbox/VAAPI/D3D11VA/NVDEC all decode HDR) |

### Metadata

| Form | Capability |
|:--|:--|
| Static metadata (mastering display / maxCLL) | ✓ native parsing, writing and passthrough; lossless with `-c copy` |
| HDR10+ dynamic metadata | **Creation**: x265 `-DENABLE_HDR10_PLUS=ON` (vendored inside the x265 tree — inject with `-x265-params dhdr10-info=<json>`); **passthrough**: the SEI is embedded in the bitstream, so copy keeps it automatically |
| Dolby Vision decode | ✓ native: the hevc decoder + full RPU parsing (including DM L1~L11 extension blocks); profile 8 falls back to the HDR10 base layer and plays as-is, profile 5's correct colors are a tone-mapping matter — see below |
| Dolby Vision passthrough/muxing | ✓ native: the RPU rides inside the bitstream's NAL units, so `-c copy` keeps it automatically; the mp4/mov muxer writes the `dvcC`/`dvvC` configuration boxes |
| Dolby Vision metadata surgery | ✓ native `dovi_rpu` bitstream filter (strip/rewrite); ffprobe prints the full DV configuration record |
| Dolby Vision **encoding** | ✓ native to x265 (since 3.0; profiles 5/8.1/8.2, plus 8.4 since 3.6): `-x265-params dolby-vision-profile=8.1:dolby-vision-rpu=rpu.bin` — x265 interleaves the RPU into the bitstream frame by frame. **Boundary**: the RPU is creative metadata and must already exist — extract it from the original DV source with dovi_tool's `extract-rpu`, or obtain it from Dolby's toolchain; ffmpeg itself has no "extract RPU to file" path |

### Tone mapping & playback

| Path | Windows | Linux | macOS |
|:--|:-:|:-:|:-:|
| `zscale` + `tonemap` (CPU — hable/mobius/reinhard) | ✓ | ✓ | ✓ |
| `tonemap_opencl` | ✓ | ✓ | — |
| `tonemap_vaapi` | — | ✓ (x86) | — |
| **`libplacebo` filter** (bt.2446a/spline/mobius + GPU acceleration — the strongest path) | ✓ | ✓ | ✓ |
| ffplay `-enable_vulkan` HDR renderer (libplacebo-driven, opt-in) | ✓ | ✓ | ✓ |

**Dolby Vision has exactly one correct-color path**: libplacebo + libdovi. DV (especially profile 5's IPTPQc2) is not a plain PQ matrix — the per-frame polynomial reshaping coefficients and NLQ dequantization inside the RPU must participate in color reconstruction; a bare decode-then-convert is purple-green garbage. libdovi parses the RPU and libplacebo performs the reshaping + IPT→RGB inside shaders (wired on all three platforms: linux/mac build the cargo-c chain from source, windows consumes MSYS2's prebuilt package). vf_libplacebo's `apply_dolbyvision` is **on by default** — after the RPU reshaping the image is reconstructed as BT.2020+PQ and tone-mapped to the target from there. Correct DV→SDR conversion:

```sh
ffmpeg -i dv.mp4 -vf libplacebo=tonemapping=bt.2446a:colorspace=bt709:color_primaries=bt709:color_trc=bt709:format=yuv420p ...
```

### Vulkan runtime requirements

Everything libplacebo does hangs off a vulkan device — the binaries ship no driver and look for one in the system at runtime:

| Platform | Runtime |
|:--|:--|
| Windows | Carried by the GPU vendor driver (installing NVIDIA/AMD/Intel drivers is enough) |
| Linux default track | The distro's vulkan driver package (mesa-vulkan-drivers etc.) |
| Linux `-legacy` static track | **Inherent boundary**: a static-glibc process dlopening the system driver drags in a second libc and crashes (vf_libplacebo/`-enable_vulkan` usability is limited; the compile-time capabilities are embedded all the same) |
| macOS | **KosmicKrisp preferred on macOS 26+ / Apple Silicon** (Vulkan SDK or Mesa channel — fully Vulkan 1.4 conformant); **MoltenVK for older macOS**; with neither installed the vulkan backend absents itself gracefully and playback falls back to the CPU path |

## Included libraries

The tables list the **build inputs** (the `features/` and `sources/` manifests plus the `src/recipes/` recipes); what a given build actually enabled is recorded in its bundled `BUILDINFO.info` — a library that fails is simply absent and documented, it never aborts the build.

### Video codecs

| Library | Purpose | Windows x86_64 | Windows arm64 | Linux x86_64 | Linux arm64 | macOS arm64 |
|:--|:--|:-:|:-:|:-:|:-:|:-:|
| libx264 | H.264 encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| x265 | HEVC encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| kvazaar | HEVC encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| libaom | AV1 codec | ✓ | ✓ | ✓ | ✓ | ✓ |
| dav1d | AV1 decode | ✓ | ✓ | ✓ | ✓ | ✓ |
| svt-av1 | AV1 encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| rav1e | AV1 encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| libvpx | VP8/VP9 codec | ✓ | ✓ | ✓ | ✓ | ✓ |
| openh264 | H.264 codec | ✓ | ✓ | ✓ | ✓ | ✓ |
| openapv | APV codec | ✓ | ✓ | ✓ | ✓ | ✓ |
| xvid | MPEG-4 encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| libtheora | Theora codec | ✓ | ✓ | ✓ | ✓ | ✓ |
| vvenc | VVC/H.266 encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| xeve / xevd | EVC codec | ✓ | ✓ | ✓ | ✓ | ✓ |
| lcevcdec | LCEVC decode | ✓ | — | ✓ | ✓ | ✓ |
| uavs3d | AVS3 decode | ✓ | — | ✓ | ✓ | ✓ |
| davs2 / xavs2 | AVS2 decode/encode | ✓ | — | ✓ | — | — |
| libjxl | JPEG XL | ✓ | ✓ | ✓ | ✓ | ✓ |
| libopenjpeg | JPEG 2000 | ✓ | ✓ | ✓ | ✓ | ✓ |
| libwebp | WebP | ✓ | ✓ | ✓ | ✓ | ✓ |
| svtjpegxs | JPEG XS | ✓ | — | ✓ | — | — |
| AviSynth | frameserver input | ✓ | ✓ | ✓ | ✓ | ✓ |

(For why a cell is empty see the "Per-architecture absences" table above.)

### Audio codecs & processing

| Library | Purpose | Windows x86_64 | Windows arm64 | Linux x86_64 | Linux arm64 | macOS arm64 |
|:--|:--|:-:|:-:|:-:|:-:|:-:|
| libopus | Opus | ✓ | ✓ | ✓ | ✓ | ✓ |
| libvorbis | Vorbis | ✓ | ✓ | ✓ | ✓ | ✓ |
| libmp3lame | MP3 encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| twolame | MP2 encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| libspeex | Speex | ✓ | ✓ | ✓ | ✓ | ✓ |
| libshine | fixed-point MP3 encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| libgsm | GSM | ✓ | ✓ | ✓ | ✓ | ✓ |
| libcodec2 | Codec2 low-bitrate speech | ✓ | ✓ | ✓ | ✓ | ✓ |
| libilbc | iLBC | ✓ | ✓ | ✓ | ✓ | ✓ |
| liblc3 | LC3 / LE Audio | ✓ | ✓ | ✓ | ✓ | ✓ |
| opencore-amrnb/wb | AMR codec | ✓ | ✓ | ✓ | ✓ | ✓ |
| vo-amrwbenc | AMR-WB encode | ✓ | ✓ | ✓ | ✓ | ✓ |
| libsoxr | high-quality resampling | ✓ | ✓ | ✓ | ✓ | ✓ |
| librubberband | time-stretch / pitch-shift | ✓ | ✓ | ✓ | ✓ | ✓ |
| libbs2b | binaural headphone enhancement | ✓ | ✓ | ✓ | ✓ | ✓ |
| libmysofa | HRTF spatial audio | ✓ | ✓ | ✓ | ✓ | ✓ |
| libmodplug / libopenmpt / libgme | tracker / game music | ✓ | ✓ | ✓ | ✓ | ✓ |
| chromaprint | audio fingerprinting | ✓ | ✓ | ✓ | ✓ | ✓ |
| OpenAL | audio capture device | ✓ | ✓ | ✓ | ✓ | ✓ |
| libflite | speech synthesis | ✓ | ✓ | ✓ | ✓ | ✓ |
| pocketsphinx | speech recognition | ✓ | ✓ | ✓ | ✓ | ✓ |
| whisper.cpp | speech-to-text filter ¹ | ✓ | ✓ | ✓ | ✓ | ✓ |
| ~~fdk-aac~~ | AAC codec | excluded | excluded | excluded | excluded | excluded |

¹ macOS builds whisper.cpp with the Metal GPU backend (the `af_whisper` filter runs on the GPU on Apple Silicon; Windows/Linux use the Vulkan backend — the driver is pulled in by the loader only when used, so there is no hard GPU dependency).

### Subtitles, fonts, filters

| Library | Purpose | Windows x86_64 | Windows arm64 | Linux x86_64 | Linux arm64 | macOS arm64 |
|:--|:--|:-:|:-:|:-:|:-:|:-:|
| libass | ASS/SSA subtitle rendering | ✓ | ✓ | ✓ | ✓ | ✓ |
| freetype / harfbuzz / fribidi | fonts & shaping | ✓ | ✓ | ✓ | ✓ | ✓ |
| fontconfig / libunibreak | font config / line breaking | ✓ | ✓ | ✓ | ✓ | ✓ |
| libaribcaption / aribb24 | ARIB subtitles (Japanese TV) | ✓ | ✓ | ✓ | ✓ | ✓ |
| libzvbi | teletext subtitles | ✓ | ✓ | ✓ | ✓ | ✓ |
| libzimg | color/scale | ✓ | ✓ | ✓ | ✓ | ✓ |
| libvidstab | video stabilization | ✓ | ✓ | ✓ | ✓ | ✓ |
| libvmaf | quality assessment | ✓ | ✓ | ✓ | ✓ | ✓ |
| frei0r | video effect plugins | ✓ | ✓ | ✓ | ✓ | ✓ |
| lcms2 | ICC color management | ✓ | ✓ | ✓ | ✓ | ✓ |
| librsvg + cairo | SVG decoding + `drawvg` vector-graphics filter | ✓ | ✓ | ✓ | ✓ | ✓ |
| libplacebo + Vulkan | GPU filter chain (tone mapping / HDR) | ✓ | ✓ | ✓ | ✓ | ✓ |
| OpenCL | GPU filters | ✓ | ✓ | ✓ | ✓ | — |
| lilv (LV2) | audio plugin host | ✓ | ✓ | ✓ | ✓ | ✓ |
| LADSPA | audio plugin host | ✓ | ✓ | ✓ | ✓ | ✓ |
| VapourSynth | frameserver input | ✓ | ✓ | ✓ | ✓ | — |
| libtesseract | OCR filter | ✓ | ✓ | ✓ | ✓ | ✓ |
| libqrencode / libquirc | QR code generate/detect | ✓ | ✓ | ✓ | ✓ | ✓ |
| liblensfun | lens correction | ✓ | ✓ | ✓ | ✓ | ✓ |
| SDL2 | ffplay display/interaction backend | ✓ | ✓ | ✓ | ✓ | ✓ |

### Protocols, containers, optical media

| Library | Purpose | Windows x86_64 | Windows arm64 | Linux x86_64 | Linux arm64 | macOS arm64 |
|:--|:--|:-:|:-:|:-:|:-:|:-:|
| GnuTLS | TLS (see table above) | ✓ | ✓ | ✓ | ✓ | — |
| Secure Transport | TLS (see table above) | — | — | — | — | ✓ |
| libsrt | SRT protocol | ✓ | ✓ | ✓ | ✓ | ✓ |
| libssh | SFTP protocol | ✓ | ✓ | ✓ | ✓ | ✓ |
| librist | RIST protocol | ✓ | ✓ | ✓ | ✓ | ✓ |
| libcurl | HTTP/HTTPS and more | ✓ | ✓ | ✓ | ✓ | ✓ |
| zeromq | ZMQ messaging | ✓ | ✓ | ✓ | ✓ | ✓ |
| librabbitmq | AMQP | ✓ | ✓ | ✓ | ✓ | ✓ |
| librtmp | RTMP (rtmpe/rtmps/rtmpt) | ✓ | ✓ | ✓ | ✓ | ✓ |
| libxml2 | DASH/XML | ✓ | ✓ | ✓ | ✓ | ✓ |
| libbluray / libudfread | Blu-ray | ✓ | ✓ | ✓ | ✓ | ✓ |
| libdvdnav / dvdread / dvdcss | DVD | ✓ | ✓ | ✓ | ✓ | ✓ |
| libcdio(-paranoia) | CD ripping | ✓ | ✓ | ✓ | ✓ | ✓ |
| libcaca | ASCII-art output | ✓ | ✓ | ✓ | ✓ | ✓ |
| libdc1394 / raw1394 | IEEE1394 capture (kernel API, Linux only) | — | — | ✓ | ✓ | — |
| gmp | bignum arithmetic | ✓ | ✓ | ✓ | ✓ | ✓ |

### Compression & system

zlib, bzip2, xz (lzma), snappy, iconv are compiled into FFmpeg — on all five platforms. zstd and brotli exist only as dependency-stack members (zstd doubles as the `.tar.zst` deps-bundle compressor); neither is enabled as an FFmpeg feature (no `--enable-libzstd`/`--enable-libbrotli`).
Linux additionally: ALSA, PulseAudio, the libxcb/X11 family, V4L2, libdrm; all statically linked.

> Supporting dependencies (e.g. glib/cairo/pango, nettle/hogweed, SDL's X11 deps) are pulled in automatically by the feature libraries and are not listed individually.

## How it builds

The driver is a single Rust crate at the repository root (`cargo build --release` produces one dependency-free binary); its subcommands are the pipeline stages:

```
FFmpeg-Builds-Full <build|build-all|packages|extras|ffmpeg|package|save-deps|smoke|features|sources>
```

`build-all` produces every shipped variant in one run (static → shared → debug → shared-debug): the shared base (packages + extras) runs once, then per-variant plans, four-way parallel configure, serial `make -jN` across variants, and per-variant install→package — dependencies are never rebuilt, ffmpeg itself compiles four times; the CI build steps call exactly this command.

- **Feature switches** (`features/*.yaml`): the single source of truth for FFmpeg configure flags. Four merge layers — `base.yaml` (always on), `common.yaml` (all platforms), `misc.yaml` (misc items in per-platform sections) and `<os>-<arch>.yaml` (platform specifics); keys are feature names, values `enable`/`disable`, and a repeated key across files is a hard error. Every `enable` must also pass a local probe (pkg-config / file existence) — **a failed probe is a hard error**: silent degradation ships a short binary while pretending all is well, so turning a feature off means an explicit `disable` in the yaml — intent lives in this one place. Recipe builds are linked to feature intent: a recipe flagged `--enable-X` is not built when X is `disable` for this platform (undeclared counts); recipes carrying `flags: "-"` are the infrastructure exemption (libs other libraries depend on, e.g. freetype→libass, gnutls→libcurl — the feature switch governs whether FFmpeg uses them, never whether another lib links them).
- **Source manifests** (`sources/*.yaml`): the same layered merge; values describe how to fetch — `archive` for fixed tarballs (optional `sha256` check), `git` for repositories **fully pinned**: at build time the driver only fetches+checks out — `pin:` (the exact commit written back by `update-sources`) wins, `ref:` (a manual branch/tag/sha pin) is the fallback, and having neither is a hard error; `mirrors:` lists fallback repos tried in order when the primary clone fails. **The exception is a branch-shaped ref**: it expresses intentional floating ("follow this branch"), so the updater writes no pin — ffmpeg itself is the case in point (the product, not a dependency: CI already pins it externally via `FFMPEG_SHA`, and a yaml pin would only manufacture useless churn every week plus nuke the deps cache for zero gain). Version resolution (default-branch HEAD → GitHub/GitLab CI-green gate → version-tag fallback, with datestamp fossils and pre-releases excluded) never runs at build time — it is the standalone **`update-sources`** program's job: recompute every package's newest qualifying ref and write the exact commits back into the yaml (line surgery — comments preserved bit-exactly), run fully manually — re-run it locally after editing a ref or adding an entry. Downloads are async streaming via reqwest (resume + retry backoff) and run concurrently with compilation; git pulls carry stall detection and escalating-backoff retries, and submodule-free sources fall back to host archive endpoints (GitHub `/archive/`, GitLab `/-/archive/`, googlesource `+archive`, …) when every git channel dies.
- **Library recipes** (`src/recipes/`): 132 recipes, one independent Rust module per library, grouped under `common/`, `linux/` and `windows/`; every `.ok` marker stores its recipe's source hash so changed content rebuilds automatically.
- **Dependency cache**: built dependencies pack as `deps-<platform>-<hash>.tar.zst` into the fixed `deps` Release; later runs restore it (~1–2 min) and only compile FFmpeg itself. A recipe/manifest change → a new signature → an automatic full rebuild; on timeout a `partial` package is uploaded so the next run resumes. Asset names are namespaced per branch: non-master branches (beta, PRs) publish under `<branch>--<platform>`, never poisoning master, and a branch's first run bootstraps from the unscoped (master) snapshot.
- **Platform package stacks** (`packages/*.yaml`): pacman on Windows (UCRT64/CLANGARM64 profiles), apt on Linux (newest GCC probed descending + a pyenv for build tools + Rust/cargo-c), brew on macOS.
- **Deterministic + strict configure**: all five platforms pass `--disable-autodetect` — only explicitly named libraries take part; whatever the runner image happens to install cannot sneak into the binary. A named library that fails its probe is dropped one by one to enumerate every problem (each config.log is archived), but any drop at all **refuses the build** — an incomplete artifact is never shipped. Missing required libraries (x264, x265, aom, dav1d, vpx, opus, lame, freetype, libass, webp, zlib + the platform TLS) fail immediately.
- **Four-variant products**: `build-all` emits four artifacts per platform leg — static (default, `--disable-shared`, no name suffix), shared (`--enable-shared --disable-static`, `-shared` suffix), debug (`--enable-debug=3 --disable-optimizations --disable-stripping`, `-O0 -g3` full symbols, `-debug` suffix) and shared+debug (both switches stacked, `-shared-debug` suffix). The shared base (packages + extras) runs once; ffmpeg itself compiles four times through per-variant plans → four-way parallel configure → serial `make -jN` across variants → per-variant install→package, and `dist/` accumulates all four products. One `deps-<platform>` snapshot channel as before (deps always compile `-fPIC`, so linking into shared libs is legal by construction).
- **Quality gate**: every platform leg's four artifacts each get the driver's `smoke` subcommand on a clean runner (real encodes + a check that no `--enable-nonfree` slipped in + a dynamic-dependency allowlist — the shared variant's sibling resolution is proven here in passing); the release only happens when all five legs succeed — any failure means no publish this round.

### Driver CI (`ci.yml`)

- **Every branch push / PRs to master**: `fmt --check` + `cargo check` + `clippy -D warnings` + `cargo test` (a three-OS matrix) + the `update-sources --lint` offline pin-schema validation (git entries must carry pin or ref).
- **A version change on master**: the tag `Driver-<X.Y.Z>` matching `Cargo.toml`'s version does not exist → build the driver binary on all five platforms → publish that tag as a normal release.
- Other branches get tests only — no build, no release.

### The pin updater (`update-sources`)

- **Job**: resolve every git source's newest qualifying ref (CI-green gate / version-tag priority / fossil exclusion) into exact commits and write them into the `pin:` keys of `sources/*.yaml` — the build driver only reads; this program is the sole writer of pins. A branch-shaped `ref:` is intentional floating and earns no pin (the resolution merely reports where HEAD sits, and a stale pin gets removed).
- **Local usage**: `cargo run --bin update-sources -- [--dry-run] [--only a,b,c] [--missing-only] [--lint]` (run at the repo root; API quota rides the `GITHUB_TOKEN`/`GITLAB_TOKEN` env vars).
- **Fully manual**: updates happen by running `update-sources` locally (no scheduled workflow) — re-run it after editing a `ref:` or adding an entry; the three-key model: `lock:` (sha-only full freeze, a machine no-touch zone; auto-written when an upstream stalls for four years), `ref:` (the preference — machine-advanced: a tag win writes the tag name, a HEAD win the sha; advancement is forward-only), `pin:` (the hash oracle — required for tag/branch refs and ref-less entries; fetching is always by hash).
- Note: the repo's Settings → Actions → General must allow GitHub Actions to create pull requests, or the scheduled updates fail silently.

## Triggers & configuration

- **CI→release chain**: once `ci.yml` goes fully green on master (tests + five-platform driver binaries + FFmpeg builds + clean-machine smoke), it fires a `repository_dispatch` into `release.yml` — which publishes the artifacts that very CI run already verified: driver binaries ship under `Driver-<version>` (when the version changed) plus the rolling `Driver-latest` bucket, and FFmpeg products ship as a date-tagged release plus rolling `latest`. Artifacts compile once — nothing is rebuilt.
- **Scheduled FFmpeg builds**: cron `0 0 */3 * *` (00:00 UTC / 08:00 Beijing on the 1st, 4th, 7th… of each month; cron cannot express "every 72 hours" exactly, so the gap shortens to 1–2 days around month end; GitHub may delay triggers during peak minutes). Schedules only ever run on master (the default branch) **and only after the first complete successful build** (proven by the `latest` tag). They always build FFmpeg with the newest *released* driver binary, publishing normal date-tagged releases while rolling `latest` forward.
- **Non-master branches**: nothing builds automatically; `scheduled.yml` can be dispatched manually and ships as a **pre-release** — `latest` untouched.
- **Manual**: Actions → "Scheduled FFmpeg Build" → "Run workflow", with an optional `publish` toggle.
- **Driver CLI options** (`FFmpeg-Builds-Full <command> [options]` — both `--opt=value` and `--opt value` work): `--work`/`--dist`/`--msys2` (paths), `--repo`/`--ref`/`--sha` (source pinning — the `ffmpeg:` key in `sources/base.yaml` is the repo/ref source of truth: the primary `git://git.ffmpeg.org/ffmpeg.git` falls back through `mirrors:` in order, an explicit `--repo` is a single repo with no fallback), `--mirror` (pacman mirror: ustc/tuna/aliyun/repo, short `-m`), `--jobs` (parallelism), `--debug` (-g3 + no optimizations + keep symbols), `--shared` (shared build, below), `--ccache`. Each option forwards to its namesake env var (`--work` → `FFBUILD_WORK`, …), so CI workflows passing env directly are equivalent.
- **Shared-build switch**: `--shared` (or a non-empty `FFBUILD_SHARED`) flips the artifact to shared form (`--enable-shared --disable-static`) — `bin/` gains `av*.dll`/`lib*.so.N`/`lib*.dylib` sitting next to the executables and resolving sibling-wise (PE directory search on Windows, `@loader_path` on macOS, a patchelf'd `$ORIGIN` on Linux — no environment variables needed); the artifact name carries a `-shared` suffix. Dependencies stay static archives baked into the shared libraries — no extra DLL/.so sprawl. Deps always compile `-fPIC` on Linux/macOS (~free on x86_64/arm64), so one deps snapshot serves both static and shared products; macOS artifacts still can't be "fully shared" — system frameworks (VideoToolbox etc.) remain dynamic dependencies forever.
- **Env-only variables**: `FFBUILD_REPO_ROOT` (explicit repository-root override; by default the driver searches upward from the current directory first and the executable's directory second — released binaries never depend on the build machine's path), `GITHUB_TOKEN`/`GH_TOKEN` and `GITLAB_TOKEN`/`GL_TOKEN` (git-source CI quota / private instances — secrets ride env, not argv), the `HTTPS_PROXY` family (reqwest honours them natively); `FFBUILD_CHILD`/`FFMPEG_GDB` are internal parent↔child plumbing, not user knobs.

## Notes

- The repository must stay **public** — arm/macOS runners are free only for public repos.
- The first run (or the first after a manifest/recipe change) must compile all dependencies and takes hours; a single job is capped at 6 hours, and what doesn't finish resumes via the `partial` package.
- The `deps` Release is managed by the pipeline and can be deleted wholesale; it gets rebuilt next run.
- Debugging failures: the `logs-<platform>` artifact (kept 7 days) contains per-library logs; the `build-<platform>` artifact (kept 3 days) contains any finished archives (all four variants in one).
- GitHub disables scheduled workflows after 60 days of inactivity on public repos; an occasional commit is the most reliable fix.
- Source version resolution no longer happens at build time — builds touch no API at all; only `update-sources` (run locally, fully manual) resolves, and it needs the GitHub/GitLab APIs: CI uses `GITHUB_TOKEN` automatically for GitHub, a `GITLAB_TOKEN` secret/variable can be configured for GitLab (self-hosted instances included), and local runs should set a token since anonymous quota is tight. On poor networks, set a proxy (`HTTPS_PROXY`). After hand-editing a `ref:` or adding a git entry, re-run `update-sources` to write the pin — otherwise the build fails loudly (fetching by name is forbidden — a pin oracle must be present).
- Non-free libraries like fdk-aac must be built by yourself — such binaries are **not redistributable**.


## License

The build artifacts are **GPLv3** (FFmpeg and each dependency keep their own licenses). The driver program and pipeline files in this repository are likewise released under **GPLv3** (see `LICENSE` in the root).

//! tesseract 配方：OCR 库
//! tesseract recipe: OCR library

use crate::buildsys;
use crate::extras::{Ctx, Recipe};
use crate::fsx;
use crate::pkgcfg;
use crate::recipes::r;
use crate::sys;

/// 配方表项 / recipe table entry
pub fn recipe() -> Recipe {
    let mut x = r(
        "tesseract",
        "linux,mac,windows",
        "tesseract",
        "--enable-libtesseract",
        body,
    );
    x.src = include_str!("tesseract.rs");
    x
}

/// 构建 libtesseract / Build libtesseract
fn body(ctx: &Ctx) -> Result<(), String> {
    let e = sys::env();
    let src = ctx.src()?;
    let cm = src.join("CMakeLists.txt");
    // check_leptonica_tiff_support() 的 try_run 连生成都过不了（leptonica
    // 导出目标引用 WebP::webp 却没有 find_package）——去掉探测
    // its try_run fails to even generate (leptonica's exported targets
    // reference WebP::webp without find_package) — drop the probe
    fsx::sed_i(
        "s/check_leptonica_tiff_support()/#check_leptonica_tiff_support()/",
        &cm,
        &src,
    )?;
    // 不构建 bin/tesseract：FFmpeg 只消费 libtesseract.a，而可执行文件的
    // 静态链接顺序无解（libwebp.a 的尾部出现会在组外拉入 SharpYuv* 引用）
    // don't build bin/tesseract: FFmpeg only needs libtesseract.a and the
    // binary's static link order is unfixable (libwebp.a's tail occurrence
    // pulls SharpYuv* refs outside the group)
    for pat in [
        "s/^add_executable(tesseract src\\/tesseract.cpp)$/#&/",
        "s/^target_link_libraries(tesseract libtesseract)$/#&/",
        "s/^  target_link_libraries(tesseract \\${TIFF_LIBRARIES})$/#&/",
        "s/^  target_link_libraries(tesseract pthread)$/#&/",
        "s/^install(TARGETS tesseract DESTINATION bin)$/#&/",
    ] {
        fsx::sed_i(pat, &cm, &src)?;
    }
    // Windows ARM64 的 CMAKE_SYSTEM_PROCESSOR 是大写 "ARM64"，而上游
    // 检测链只匹配小写 arm64/aarch64 ——落入 else 分支后 HAVE_NEON=FALSE，
    // NEON 实现文件（dotproductneon/functionsneon/intsimdmatrixneon）不
    // 参与编译；但 simddetect.cpp 依编译器宏 __aarch64__ 无条件引用 NEON
    // 符号，链接 libtesseract 时 TanhVectorNEON/DotProductNEON 等全部未定
    // 义，FFmpeg configure 链接测试失败丢库。大小写修正对其它平台是纯增
    // 量、无副作用（上游 main 至今未修，钉版源码必须命中否则报错）/
    // Windows ARM64 reports CMAKE_SYSTEM_PROCESSOR as uppercase "ARM64"
    // while upstream's detection chain only matches lowercase arm64/aarch64
    // — falling into the else branch with HAVE_NEON=FALSE, so the NEON
    // implementation files (dotproductneon/functionsneon/intsimdmatrixneon)
    // never compile; yet simddetect.cpp references NEON symbols
    // unconditionally via the compiler macro __aarch64__, leaving
    // TanhVectorNEON/DotProductNEON etc. undefined at libtesseract link
    // time and failing FFmpeg's configure probe. The case fix is a pure
    // no-op superset elsewhere (upstream main is still unfixed; the pinned
    // source must match or we fail loudly)
    let neon_fixed = r#"elseif(CMAKE_SYSTEM_PROCESSOR MATCHES "arm64|ARM64|aarch64.*|AARCH64.*")"#;
    if !fsx::contains(&cm, neon_fixed) {
        fsx::replace_in(
            &cm,
            r#"elseif(CMAKE_SYSTEM_PROCESSOR MATCHES "arm64|aarch64.*|AARCH64.*")"#,
            neon_fixed,
        )?;
        if !fsx::contains(&cm, neon_fixed) {
            return Err(
                "tesseract: ARM64 NEON detection patch did not apply — upstream CMakeLists.txt changed?"
                    .into(),
            );
        }
    }
    // M_PI 在严格 -std=c++20 + mingw 头文件下要 _USE_MATH_DEFINES 才
    // 现身（baseapi.cpp:2284 裸用它）；其它平台定义了也不碍事 /
    // M_PI only appears with _USE_MATH_DEFINES under strict -std=c++20
    // + mingw headers (baseapi.cpp:2284 uses it bare); harmless where
    // it's already defined
    let _g = sys::EnvGuard::append(&[("CXXFLAGS", "-D_USE_MATH_DEFINES")]);
    buildsys::cmake_build(
        &src,
        &[
            "-DBUILD_TRAINING_TOOLS=OFF",
            "-DSW_BUILD=OFF",
            "-DBUILD_TESTS=OFF",
            "-DDISABLE_ARCHIVE=ON",
            "-DDISABLE_CURL=ON",
        ],
    )?;
    // tesseract.pc 不总带 C++ 运行时；并入已有 Libs.private 键（上游发
    // 空键，裸追加会产生重复字段）/ tesseract.pc does not always carry the
    // C++ runtime; merge into the existing Libs.private key (a raw append
    // would duplicate the field)
    pkgcfg::libs_private("tesseract", &[&e.cxxrt]);
    Ok(())
}

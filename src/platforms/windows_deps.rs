//! Windows deps overlay：deps release 的恢复/发布与产物修正。
//! 库前缀构建一次被每轮复用（deps-<platform>-*.tar.zst），pacman 拥有的
//! 路径永远不上 overlay 的车——恢复时跳过、发布时剔除。deps_fixup 在
//! pacman 新装的文件上每轮重新推导全部 .pc/归档补丁。
//! Windows deps overlay: restore/publish of the deps release plus the
//! fixups. The library prefix is built once and reused every run
//! (deps-<platform>-*.tar.zst); pacman-owned paths never ride the overlay —
//! skipped at restore, dropped from the publish manifest. deps_fixup
//! re-derives every .pc/archive patch on pacman's fresh files each run.

use crate::sys::{self, Env};
use crate::{coff, deps, fsx, log, pkgcfg, recipes};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// deps 签名：包表 + 全部配方源码 + 引擎版本 + MSYSTEM + 修订号。
/// 输入变了前缀就得重验 extras（恢复方清标记、配方按 .ok 哈希自选）。
/// The deps signature: package table + every recipe source + the engine
/// marker + MSYSTEM + a revision tag. Changed inputs mean the prefix must
/// re-verify extras (restore clears the markers; recipes self-select via
/// their .ok hashes).
fn sig() -> String {
    let e = sys::env();
    let mut srcs = String::new();
    for r in recipes::table() {
        srcs.push_str(r.name);
        srcs.push('\n');
        srcs.push_str(r.src);
        srcs.push('\n');
    }
    deps::key(&[
        &crate::manifest::packages::file_path("windows.yaml").to_string_lossy(),
        &srcs,
        &format!("{}-engine", env!("CARGO_PKG_VERSION")),
        &e.msystem,
        "cv2",
    ])
}

/// 前缀内任何已装 pacman 包拥有的文件（./relative 形式）——include/ 整树
/// 除外（那棵树归 extras；aribcc_config.h 唯一例外回列，它是打补丁而非
/// 替换的头文件）。vendored 清单 lib/.vendored-* 里的路径名义归 pacman、
/// 实为 extras 产物，从清单剔除（不然自建 glib 永远上不了车）。
/// Every pacman-owned file under the prefix in ./relative form — except
/// the include/ tree (extras own that; aribcc_config.h is the single
/// re-listed exception, a header we PATCH not replace). Paths in the
/// vendored manifests lib/.vendored-* nominally belong to pacman but are
/// extras output — dropped so self-built glib can ride the overlay.
fn pacman_files() -> Vec<String> {
    let e = sys::env();
    let pfx = format!("{}/", e.env_prefix);
    let owned: HashSet<String> = sys::capture("pacman", &["-Qlq"], &e.work)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix(&pfx).map(|r| format!("./{r}")))
        .collect();
    // vendored 豁免集 / vendored exemption set
    let mut vlist: HashSet<String> = HashSet::new();
    let libdir = e.prefix_win.join("lib");
    if let Ok(rd) = std::fs::read_dir(&libdir) {
        for ent in rd.flatten() {
            if ent.file_name().to_string_lossy().starts_with(".vendored-") {
                for l in fsx::read(&ent.path()).lines() {
                    let l = l.trim();
                    if l.starts_with("./") && !l.contains("..") {
                        vlist.insert(l.to_string());
                    }
                }
            }
        }
    }
    let mut out: Vec<String> = owned
        .iter()
        .filter(|f| {
            (!f.starts_with("./include/") || f.as_str() == "./include/aribcaption/aribcc_config.h")
                && !vlist.contains(*f)
        })
        .cloned()
        .collect();
    out.sort();
    out
}

/// 前缀文件清单（./relative 排序形式，deps-before/after 快照用）
/// Sorted ./relative file listing of the prefix (deps-before/after snaps)
fn prefix_listing(e: &Env) -> Vec<String> {
    let mut v: Vec<String> = fsx::walk(&e.prefix_win)
        .iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(&e.prefix_win).ok()?;
            Some(format!("./{}", rel.to_string_lossy().replace('\\', "/")))
        })
        .collect();
    v.sort();
    v
}

/// shaderc_combined.pc → shaderc.pc 遮蔽 + CXXRT；spirv-cross-c-shared.pc
/// 静态版手写（pacman 那份指共享库，会让 libplacebo 门槛每轮重跑）。
/// Shadow shaderc_combined.pc -> shaderc.pc + CXXRT; hand-write the static
/// spirv-cross-c-shared.pc (pacman's points at the shared lib and would
/// refail libplacebo's static gate every run).
fn shaderc_shadow(e: &Env) {
    let pcdir = e.prefix_win.join("lib/pkgconfig");
    let comb = pcdir.join("shaderc_combined.pc");
    let shp = pcdir.join("shaderc.pc");
    if comb.is_file() {
        let _ = std::fs::copy(&comb, &shp);
        if !pkgcfg::token_present(&shp, &e.cxxrt) {
            pkgcfg::libs_private("shaderc", &[&e.cxxrt]);
        }
    }
    if pkgcfg::exists("spirv-cross-c-shared") {
        let scv = {
            let v = pkgcfg::modversion("spirv-cross-c-shared");
            if v.is_empty() {
                "0.29.0".to_string()
            } else {
                v
            }
        };
        let _ = fsx::write(
            &pcdir.join("spirv-cross-c-shared.pc"),
            &format!(
                "prefix={}\nlibdir=${{prefix}}/lib\nincludedir=${{prefix}}/include/spirv_cross\n\nName: spirv-cross-c-shared\nDescription: C API for SPIRV-Cross (static)\nVersion: {scv}\nLibs: -L${{libdir}} -lspirv-cross-c -lspirv-cross-glsl -lspirv-cross-hlsl -lspirv-cross-reflect -lspirv-cross-msl -lspirv-cross-util -lspirv-cross-core {}\nCflags: -I${{includedir}}\n",
                e.prefix, e.cxxrt
            ),
        );
    }
}

/// 恢复 deps overlay：取最新产物 → vendored 清单预提取 → 扣 pacman 拥有
/// 文件解压 → 签名不符清 extras 标记 → shaderc 遮蔽 → 记前缀快照。
/// Restore the deps overlay: fetch the newest asset -> pre-extract the
/// vendored manifests -> unpack skipping pacman-owned files -> clear the
/// extras markers when the signature differs -> shaderc shadowing ->
/// snapshot the prefix for the publish delta.
pub fn restore() -> Result<(), String> {
    let e = sys::env();
    let sig = sig();
    fsx::write(&e.work.join("deps-sig"), &sig)?;
    let ddir = e.work.join("deps");
    if let Ok(asset) = deps::fetch(&e.plat_pkg(), &ddir) {
        fsx::write(&e.work.join("deps-restored"), &asset)?;
        log::group_begin(&format!("Restore deps overlay ({asset})"));
        let apath = ddir.join(&asset);
        let aposix = sys::win_to_posix(&apath, &e.msys2_root);
        // 记住 overlay 内容：发布清单是它 + 本轮 extras 新增之并集
        // remember the overlay's contents — the publish manifest is the
        // union of this and what the extras add now
        let oldman =
            sys::capture("tar", &["-I", "zstd", "-tf", &aposix], &e.work).unwrap_or_default();
        fsx::write(&e.work.join("deps-old-manifest.txt"), &oldman)?;
        // vendored 清单先单独落地——pacman_files 要靠它们豁免 / vendored
        // manifests first — pacman_files needs them for the exemptions
        let _ = sys::bash(
            &format!(
                "tar -C '{}' -I zstd -xf '{}' --wildcards './lib/.vendored-*' 2>/dev/null || true",
                e.env_prefix, aposix
            ),
            &e.work,
        );
        // pacman 拥有的成员整批跳过（overlay 副本可能陈旧/损坏）
        // skip every pacman-owned member (the overlay copy may be stale)
        let owned: HashSet<String> = pacman_files().into_iter().collect();
        fsx::write(
            &e.work.join("pacman-files.txt"),
            &owned.iter().cloned().collect::<Vec<_>>().join("\n"),
        )?;
        let skip: Vec<&str> = oldman.lines().filter(|l| owned.contains(*l)).collect();
        fsx::write(&e.work.join("deps-skip.txt"), &skip.join("\n"))?;
        let skiposix = sys::win_to_posix(&e.work.join("deps-skip.txt"), &e.msys2_root);
        sys::bash_ok(
            &format!(
                "tar -C '{}' -I zstd -xf '{}' --exclude-from='{}'",
                e.env_prefix, aposix, skiposix
            ),
            &e.work,
        )?;
        // 资产留档：save() 的内容级 dirty 判定要拿它逐字节对比（包不大，
        // work 目录随轮次清理）/ keep the asset around — save()'s
        // content-level dirty check byte-compares against it (it's small
        // and the work dir gets cleaned every run anyway)
        // 输入集不符 → extras 重跑；.ok 标记保留（带源哈希自选）
        // different inputs -> extras re-check; .ok markers stay (they carry
        // the per-recipe source hash and self-select)
        let sigfile = e.prefix_win.join(".deps-sig");
        if fsx::read(&sigfile).trim() != sig {
            log::log("deps overlay was built for different inputs; extras will re-check");
            let exdir = e.prefix_win.join(".extras");
            for f in ["done", "status.txt", "flags.txt"] {
                fsx::rm_rf(&exdir.join(f));
            }
        }
        log::group_end();
    }
    fsx::write(&e.prefix_win.join(".deps-sig"), &sig)?;
    // 恢复的 status 是旧 run 的；发布只要本轮真跑过的配方。done 同样
    // 无条件清：历史 partial 快照可能带着"跑完但带失败"的旧标记——
    // extras 没跑时它会被 save() 误读成完成（status 非空那条防线挡不
    // 住 status.txt 也恢复了旧内容的边角）/ a restored status file is
    // stale — publish wants only recipes that ran this time. done is
    // dropped unconditionally too: historical partial snapshots can carry
    // the old "finished with failures" marker — with extras never run it
    // could be misread as complete
    fsx::rm_rf(&e.prefix_win.join(".extras/status.txt"));
    fsx::rm_rf(&e.prefix_win.join(".extras/done"));
    shaderc_shadow(e);
    // 配方构建期就要健康的 .pc：fixup 的 Requires 愈合跑在配方之后
    // （postfix），恢复出的旧损伤会让 meson 的 dependency() 走
    // pkg-config 失败、CMake 兜底误选 .dll.a 导入库（实证：
    // harfbuzz.pc `glib-2.0 2.30.0` 裸版本号 → fontconfig 的
    // freetype2 探测落 cmake 抓到 libfreetype.dll.a）。每轮 restore
    // 后先愈合再进 extras；heal_req_ops 幂等，健康文件原样过 /
    // recipes need healthy .pc files at build time: fixup's Requires
    // healing runs after recipes (postfix), and a restored legacy
    // lesion makes meson's dependency() fail pkg-config and fall back
    // to CMake grabbing a .dll.a import lib (observed: harfbuzz.pc's
    // bare `glib-2.0 2.30.0` sent fontconfig's freetype2 probe to
    // cmake, which picked libfreetype.dll.a). Heal every pass after
    // restore, before extras; heal_req_ops is idempotent and healthy
    // files pass through unchanged
    for d in [
        e.prefix_win.join("lib/pkgconfig"),
        e.prefix_win.join("share/pkgconfig"),
    ] {
        for p in fsx::walk(&d) {
            if p.extension().is_some_and(|x| x == "pc") {
                let c = fsx::read(&p);
                let mut healed = pkgcfg::heal_req_ops(&c);
                let mut notes: Vec<&str> = Vec::new();
                if healed != c {
                    notes.push("Requires ops");
                }
                // libtool 泄漏的 -R rpath 记号同样要在这层剥掉：
                // 配方构建期的 pkg-config 调用一样会被它毒杀（实证：
                // zvbi 0.2.47 的 -R/ucrt64/lib 让 gcc 探测当场暴毙）/
                // libtool-leaked -R rpath tokens need stripping at this
                // layer too: recipe-time pkg-config calls are poisoned
                // by them just the same (observed: zvbi 0.2.47's
                // -R/ucrt64/lib kills gcc probes outright)
                let stripped = pkgcfg::strip_rpath_flags(&healed);
                if stripped != healed {
                    notes.push("-R rpath flags");
                    healed = stripped;
                }
                if healed != c {
                    fsx::write(&p, &healed)?;
                    log::log(&format!(
                        "restore-healed {} in {}",
                        notes.join(" + "),
                        p.file_name().unwrap_or_default().to_string_lossy()
                    ));
                }
            }
        }
    }
    // 前缀快照 + 时间戳：发布差集与 dirty 检查的基线
    // prefix snapshot + stamp: the publish delta and dirty-check baseline
    fsx::write(
        &e.work.join("deps-before.txt"),
        &prefix_listing(e).join("\n"),
    )?;
    let _ = std::fs::File::create(e.work.join("deps-stamp"));
    Ok(())
}

/// 把 <lib.a> 里的符号 <old> 改名为 <new>：逐成员提取→nm 判定→objcopy
/// 批量符号改名：归档级 `objcopy --redefine-syms` 优先（一趟
/// 全成员改写，~3 spawn）；写回失败（归档含 import-object 成员——
/// rustc staticlib 必带，objcopy 拒改）走逐成员兜底：纯 Rust 符号
/// 表扫描定位命中成员（旧版每成员 ar x+nm 两个 spawn，librav1e.a
/// ~4000 成员实证 ~150s；现在一次读档毫秒级）→ `ar x` 批量抽出 →
/// 每命中成员一次 objcopy → `ar r` 批量回填。返回值=应用到的改名
/// 对数（命中成员含哪些 old 由扫描已知，无需再 nm）。
/// Batch variant of redefine_sym: archive-wide `objcopy
/// --redefine-syms` first (one pass rewrites every member, ~3 spawns);
/// when the wholesale write fails (archives carrying import-object
/// members — rustc staticlibs always do — get refused by objcopy) a
/// member-wise fallback runs: a pure-Rust symtab scan locates hit
/// members (the old code spent an `ar x`+`nm` per member — ~150s on
/// librav1e.a's ~4000 members; now one file read in ms) -> batched
/// `ar x` -> one objcopy per hit -> batched `ar r`. Returns the count
/// of applied pairs (which olds each hit member carried is already
/// known from the scan — no nm needed).
fn redefine_syms(lib: &Path, pairs: &[(String, String)], tools: &Toolchain) -> u32 {
    let e = sys::env();
    if pairs.is_empty() {
        return 0;
    }
    let pf = e.work.join(format!("rsyms-{}.txt", std::process::id()));
    let body = pairs
        .iter()
        .map(|(o, n)| format!("{o} {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let lib_s = lib.to_string_lossy().to_string();
    if fsx::write(&pf, format!("{body}\n").as_str()).is_ok() {
        let out_s = format!("{lib_s}.rsym.tmp");
        let ok = sys::run(
            &tools.objcopy,
            &["--redefine-syms", &pf.to_string_lossy(), &lib_s, &out_s],
            &e.work,
        )
        .unwrap_or(1)
            == 0
            && std::fs::rename(&out_s, lib).is_ok();
        let _ = std::fs::remove_file(&pf);
        let _ = std::fs::remove_file(&out_s);
        if ok {
            let _ = sys::run(&tools.ranlib, &[&lib_s], &e.work);
            return pairs.len() as u32;
        }
        log::warn(&format!(
            "dedup: archive-wide --redefine-syms failed on {lib_s}; falling back to member-wise"
        ));
    }
    let mdir = e.work.join(format!("rsym-{}", std::process::id()));
    fsx::rm_rf(&mdir);
    if fsx::install_d(&mdir).is_err() {
        return 0;
    }
    // canonicalize 禁令同前 / same canonicalize ban as above
    let lib_s = lib.to_string_lossy().to_string();
    // 纯 Rust 命中扫描 / pure-Rust hit scan
    let olds: HashSet<&str> = pairs.iter().map(|(o, _)| o.as_str()).collect();
    let s = scan_lib(lib);
    let mut hits: Vec<(String, HashSet<String>)> = Vec::new();
    for m in &s.mems {
        if m.off + m.len > s.data.len() {
            continue;
        }
        let st = coff::symtab(&s.data[m.off..m.off + m.len]);
        if st.imp_name.is_some() {
            // import object——objcopy 够不着：引用扭向新名、定义滞留旧名，
            // 事后校验点名 / objcopy can't reach it — references bend
            // onto the new name while the definition stays; post-verify
            // names the loss
            continue;
        }
        let h: HashSet<String> = st
            .all_defs
            .iter()
            .chain(st.undefs.iter())
            .filter(|n| olds.contains(n.as_str()))
            .cloned()
            .collect();
        if !h.is_empty() {
            hits.push((m.name.clone(), h));
        }
    }
    // `ar x` 对同名成员只解首份——按名去重后批量抽取 / `ar x` extracts
    // only the first same-named member — dedupe names before the
    // batched extract
    let mut names: Vec<String> = hits.iter().map(|h| h.0.clone()).collect();
    names.sort();
    names.dedup();
    for chunk in names.chunks(40) {
        let mut a: Vec<String> = vec!["x".into(), lib_s.clone()];
        a.extend(chunk.iter().cloned());
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        let _ = sys::run(&tools.ar, &refs, &mdir);
    }
    // pairs 文件在 archive-wide 分支里已删——重新生成供逐成员
    // --redefine-syms / the pairs file was removed in the archive-wide
    // branch — regenerate it for per-member --redefine-syms
    let _ = fsx::write(&pf, format!("{body}\n").as_str());
    let mut applied: HashSet<String> = HashSet::new();
    let mut readd: Vec<String> = Vec::new();
    for (m, h) in &hits {
        let mp = mdir.join(m);
        if !mp.is_file() {
            continue;
        }
        if sys::run(
            &tools.objcopy,
            &[
                "--redefine-syms",
                &pf.to_string_lossy(),
                &mp.to_string_lossy(),
            ],
            &mdir,
        )
        .unwrap_or(1)
            == 0
        {
            applied.extend(h.iter().cloned());
            readd.push(m.clone());
        }
    }
    for chunk in readd.chunks(40) {
        let mut a: Vec<String> = vec!["r".into(), lib_s.clone()];
        a.extend(chunk.iter().cloned());
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        let _ = sys::run(&tools.ar, &refs, &mdir);
    }
    let _ = std::fs::remove_file(&pf);
    fsx::rm_rf(&mdir);
    if !readd.is_empty() {
        let _ = sys::run(&tools.ranlib, &[&lib_s], &e.work);
    }
    applied.len() as u32
}

/// 工具链名集合（ar/ranlib/objcopy 经 PATH 解析；nm 已被纯 Rust 符号
/// 表扫描全面替代）/ the resolved toolchain names used by the archive
/// surgeries (nm is fully replaced by the pure-Rust symtab scan)
struct Toolchain {
    ar: String,
    ranlib: String,
    objcopy: String,
}

/// 解析工具链：objcopy 依次试 env/llvm/objcopy / Resolve the tools:
/// objcopy tries env, llvm-, plain in that order
fn tools(e: &Env) -> Toolchain {
    let objcopy = ["llvm-objcopy", "objcopy"]
        .iter()
        .find(|c| sys::which(c).is_some())
        .map(|s| s.to_string())
        .unwrap_or_else(|| e.objdump.clone());
    Toolchain {
        ar: e.ar.clone(),
        ranlib: e.ranlib.clone(),
        objcopy,
    }
}

/// 一次读档、纯 Rust 成员+符号面扫描——替代每归档一次的 `nm` spawn
/// （MSYS2 下每 spawn ~200ms，~300 归档就是分钟级）。读不到/非归档
/// 返回全空集，与旧 nm 失败语义一致（交集空即该相位自然跳过）。
/// Single-read pure-Rust member + symbol scan — replaces the per-archive
/// `nm` spawn (~200ms each on MSYS2, so ~300 archives were minute-scale).
/// Unreadable/non-archive input yields all-empty sets, matching the old
/// failed-nm semantics (empty intersections make the phase a no-op).
struct LibScan {
    /// 归档字节——成员切片就地取 / archive bytes — members slice in place
    data: Vec<u8>,
    /// 成员表（名、数据偏移、长度）/ member table (name, offset, len)
    mems: Vec<coff::Member>,
    /// 宽松定义集（nm 全字母行语义：节符号/静态/I 型尽收）/ loose
    /// defined set (every nm type-letter: section syms, statics, I)
    all_defs: HashSet<String>,
    /// external 定义集（nm TDBRCSWV 白名单语义）/ external defs only
    /// (the nm TDBRCSWV whitelist semantics)
    ext_defs: HashSet<String>,
    /// 全部未定义引用名 / every undefined reference name
    undefs: HashSet<String>,
    /// `__imp_*` 未定义引用（裸名，去前缀）/ undefined `__imp_*` refs
    /// (bare names, prefix stripped)
    need_imps: HashSet<String>,
    /// `__imp_*` 有定义的归档侧导入名（普通对象 def + import-object
    /// 声明；裸名）——非空即该册是导入库性质 / `__imp_*` names this
    /// archive DEFINES (regular-object defs + import-object decls; bare
    /// names) — non-empty marks the archive as an import lib
    imp_defs: HashSet<String>,
    /// 一切 `__imp_*` 出现（引用∪定义∪import 声明；裸名）——"裸名是否有
    /// __imp_ 伴生"哨兵用 / every `__imp_*` occurrence (refs ∪ defs ∪
    /// import decls; bare names) — feeds the "bare name has an __imp_
    /// companion" sentinel
    imp_mentions: HashSet<String>,
    /// implib 性质成员名表：import-object（imp_name）+ dlltool 桩/头/尾
    /// （__imp_*/_head_*/*_iname 定义者）。自家注入的 shim.o/ffshim.o
    /// 按名豁免 / member names carrying import-library content: import
    /// objects (imp_name) plus dlltool stub/head/tail members (they
    /// define __imp_*/_head_*/*_iname). Our own injected shim.o/ffshim.o
    /// are exempted by name
    imp_members: Vec<String>,
}

fn scan_lib(p: &Path) -> LibScan {
    let mut s = LibScan {
        data: std::fs::read(p).unwrap_or_default(),
        mems: Vec::new(),
        all_defs: HashSet::new(),
        ext_defs: HashSet::new(),
        undefs: HashSet::new(),
        need_imps: HashSet::new(),
        imp_defs: HashSet::new(),
        imp_mentions: HashSet::new(),
        imp_members: Vec::new(),
    };
    s.mems = coff::members(&s.data);
    for i in 0..s.mems.len() {
        let (off, len) = (s.mems[i].off, s.mems[i].len);
        if off + len > s.data.len() {
            continue;
        }
        let st = coff::symtab(&s.data[off..off + len]);
        // implib 成员判定：短导入对象自报家门；dlltool 桩成员定义
        // `I __imp_*`、头成员定义 `I _head_*`、尾成员定义 `I __*_iname`
        // ——三类签名都按定义面认（all_defs）。shim.o/ffshim.o 是 fixup
        // 自家注入的 `__imp_` 提供者，按名豁免 / implib-member test:
        // short import objects self-declare; dlltool stub members define
        // `I __imp_*`, heads `I _head_*`, tails `I __*_iname` — all read
        // off the defined surface (all_defs). shim.o/ffshim.o are our
        // own injected __imp_ providers — exempted by name
        let impish = st.imp_name.is_some()
            || st.all_defs.iter().any(|d| {
                d.starts_with("__imp_") || d.starts_with("_head_") || d.ends_with("_iname")
            });
        if impish && s.mems[i].name != "shim.o" && s.mems[i].name != "ffshim.o" {
            s.imp_members.push(s.mems[i].name.clone());
        }
        for u in &st.undefs {
            s.undefs.insert(u.clone());
            if let Some(n) = u.strip_prefix("__imp_") {
                s.need_imps.insert(n.to_string());
                s.imp_mentions.insert(n.to_string());
            }
        }
        for d in &st.all_defs {
            if let Some(n) = d.strip_prefix("__imp_") {
                s.imp_defs.insert(n.to_string());
                s.imp_mentions.insert(n.to_string());
            }
            s.all_defs.insert(d.clone());
        }
        s.ext_defs.extend(st.ext_defs.iter().cloned());
        // import-object 成员：声明的导入名既算该册的定义面（裸名 + 链接器
        // 合成的 __imp_ 名），也是 implib 标记与伴生哨兵的输入
        // import-object member: its declared name joins this archive's
        // defined surface (bare name + the linker-synthesized __imp_
        // name) and feeds both the implib mark and the companion sentinel
        if let Some(n) = &st.imp_name {
            s.imp_defs.insert(n.clone());
            s.imp_mentions.insert(n.clone());
            s.all_defs.insert(n.clone());
            s.all_defs.insert(format!("__imp_{n}"));
        }
    }
    s
}

/// dlltool 成员名 → implib 基名：`libXsNNN.o`/`libXh.o`/`libXt.o` → `X`
/// （出自 libX.a）；`X.dllsNNN.o`/`X.dllh.o`/`X.dllt.o` → `X`（出自
/// libX.dll.a）。非 dlltool 命名 → None——调用方对不可归属成员一律保留。
/// dlltool member name -> implib base: `libXsNNN.o`/`libXh.o`/`libXt.o`
/// -> `X` (from libX.a); `X.dllsNNN.o`/`X.dllh.o`/`X.dllt.o` -> `X`
/// (from libX.dll.a). Non-dlltool names -> None — callers keep any
/// member whose home implib cannot be attributed.
fn implib_base(name: &str) -> Option<String> {
    let stem = name.strip_suffix(".o")?;
    // X.dlls00000.o / X.dllh.o / X.dllt.o（.dlls 后缀带数字编号）/
    // X.dlls00000.o / X.dllh.o / X.dllt.o (.dlls carries a numeric tail)
    for sep in [".dlls", ".dllh", ".dllt"] {
        if let Some(pos) = stem.find(sep) {
            let b = &stem[..pos];
            let rest = &stem[pos + sep.len()..];
            if !b.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return Some(b.to_string());
            }
        }
    }
    let st = stem.strip_prefix("lib")?;
    // libXh.o / libXt.o（头/尾成员，基名非空）/ libXh.o / libXt.o
    // (head/tail members; base must be non-empty)
    for suf in ['h', 't'] {
        if let Some(b) = st.strip_suffix(suf)
            && !b.is_empty()
        {
            return Some(b.to_string());
        }
    }
    // libXs00116.o —— 基名本身也可能含 s（ssleay32/ws2_32），只认最后一
    // 个 's' 且其后是纯数字 / libXs00116.o — bases may contain 's'
    // themselves (ssleay32/ws2_32), so only the last 's' followed by a
    // pure digit tail counts
    let pos = st.rfind('s')?;
    let (b, tail) = st.split_at(pos);
    if !b.is_empty() && tail.len() > 1 && tail[1..].chars().all(|c| c.is_ascii_digit()) {
        return Some(b.to_string());
    }
    None
}

/// 清旧 shim → pc 私有依赖/静态 cflag/系统库 →
/// 归档手术（dll.a 重写、sha1 改名、__imp_ 注入、rust personality、
/// blake2b 去重、kvazaar）→ librsvg 自检。在 overlay 恢复和 extras 之后
/// 跑——更早做会被它们写的文件覆盖。
/// The full deps_fixup port: purge stale shims -> pc private deps/static
/// cflags/system libs -> archive surgery (dll.a rewrite, sha1 rename,
/// __imp_ injection, rust personality, blake2b dedup, kvazaar) -> the
/// librsvg self-check. Runs after the overlay restore AND the extras —
/// any earlier and their writes race it.
pub fn fixup() -> Result<(), String> {
    let e = sys::env();
    let t = tools(e);
    let libdir = e.prefix_win.join("lib");
    let pcdir = libdir.join("pkgconfig");
    let sharepc = e.prefix_win.join("share/pkgconfig");

    // 先清残留 shim 成员：恢复来的前缀可能带着被污染的归档，GOMP 探测
    // 必须看到干净归档 / purge leftover shim members FIRST — a restored
    // prefix may carry poisoned archives and the GOMP probe must see them
    // pristine
    for la in fsx::walk(&libdir) {
        if la.extension().map(|x| x == "a").unwrap_or(false) {
            // 纯 Rust 成员表替代 `ar t` spawn / pure-Rust member table
            // replaces the `ar t` spawn
            let has_shim = std::fs::read(&la)
                .map(|d| {
                    coff::members(&d)
                        .iter()
                        .any(|m| m.name == "shim.o" || m.name == "ffshim.o")
                })
                .unwrap_or(false);
            if has_shim {
                for s in ["shim.o", "ffshim.o"] {
                    let _ = sys::run(&t.ar, &["d", &la.to_string_lossy(), s], &e.work);
                }
                let _ = sys::run(&t.ranlib, &[&la.to_string_lossy()], &e.work);
            }
        }
    }

    log::group_begin("Patch pkg-config metadata");

    // ---- Requires.private 补齐（依赖真装了才加）/ Requires.private top-up
    // (added only when the dep is actually installed)
    // aribb24 的 DRCS 引用 png_* 却没声明 libpng / aribb24's DRCS code
    // references png_* without declaring libpng
    pkgcfg::require("aribb24", &["libpng"]);
    // chromaprint 链 FFT 后端（fftw3 双+单精度）/ chromaprint links an
    // FFT backend (fftw3 double+single)
    pkgcfg::require("libchromaprint", &["fftw3", "ffw3f"]);
    // FFmpeg 探测 "chromaprint" 而上游装 libchromaprint.pc——补别名
    // FFmpeg probes "chromaprint" while upstream ships libchromaprint.pc —
    // bridge the alias
    if !pkgcfg::pc_file("chromaprint").is_file() && pkgcfg::exists("libchromaprint") {
        let _ = fsx::write(
            &pcdir.join("chromaprint.pc"),
            &format!(
                "prefix={}\nexec_prefix=${{prefix}}\nlibdir=${{exec_prefix}}/lib\nincludedir=${{prefix}}/include\n\nName: chromaprint\nDescription: chromaprint (pkg-config alias for libchromaprint.pc)\nVersion: {}\nRequires.private: libchromaprint\nLibs.private: {}\n",
                e.env_prefix,
                pkgcfg::modversion("libchromaprint"),
                e.cxxrt
            ),
        );
        log::log("created chromaprint.pc alias (libchromaprint)");
    }
    pkgcfg::require("libaribcaption", &["fontconfig", "freetype2", "harfbuzz"]);
    // fontconfig 自造配方用 -Dxml-backend=libxml2（与 linux/mac 一
    // 致）——Requires.private 应引 libxml-2.0 而非 expat；iconv 是
    // -liconv 形 Libs 记号（token_present 命中即跳过，不重复追加）/
    // our fontconfig recipe builds with -Dxml-backend=libxml2 (same
    // as linux/mac) — Requires.private should name libxml-2.0 rather
    // than expat; iconv is a -liconv Libs token (token_present skips
    // it when already emitted)
    pkgcfg::require("fontconfig", &["libxml-2.0", "freetype2", "iconv"]);
    pkgcfg::require("harfbuzz", &["freetype2", "graphite2", "glib-2.0"]);
    // freetype↔harfbuzz 互相循环：freetype2 必须在 -lfreetype 之后再发
    // -lharfbuzz / freetype<->harfbuzz are circular: freetype2 must re-emit
    // -lharfbuzz after -lfreetype for the archive order to resolve
    pkgcfg::require("freetype2", &["harfbuzz"]);
    // FFmpeg 探测 "libmp3lame" 而 MSYS2 只发 lame.pc——补 lame.pc 并架桥
    // FFmpeg probes "libmp3lame" while MSYS2 ships only lame.pc — patch
    // lame.pc and bridge the libmp3lame name
    pkgcfg::require("lame", &["libmpg123"]);
    if !pkgcfg::pc_file("libmp3lame").is_file()
        && pkgcfg::exists("lame")
        && pkgcfg::exists("libmpg123")
    {
        let _ = fsx::write(
            &pcdir.join("libmp3lame.pc"),
            &format!(
                "prefix={}\nexec_prefix=${{prefix}}\nlibdir=${{exec_prefix}}/lib\nincludedir=${{prefix}}/include\n\nName: libmp3lame\nDescription: LAME MP3 encoder (pkg-config alias for lame.pc)\nVersion: {}\nRequires.private: lame libmpg123\n",
                e.env_prefix,
                pkgcfg::modversion("lame")
            ),
        );
        log::log("created libmp3lame.pc alias (lame + libmpg123)");
    }

    // ---- Cflags.private 静态定义（没有它们头文件把 API 标成 dllimport）
    // Cflags.private static defines (without them the headers mark every
    // API dllimport)
    for (name, flags) in [
        ("glib-2.0", &["-DGLIB_STATIC_COMPILATION"][..]),
        ("gobject-2.0", &["-DGOBJECT_STATIC_COMPILATION"][..]),
        ("gio-2.0", &["-DGIO_STATIC_COMPILATION"][..]),
        ("cairo", &["-DCAIRO_WIN32_STATIC_BUILD"][..]),
        ("libchromaprint", &["-DCHROMAPRINT_NODLL"][..]),
        ("chromaprint", &["-DCHROMAPRINT_NODLL"][..]),
        ("libmodplug", &["-DMODPLUG_STATIC"][..]),
        ("libssh", &["-DLIBSSH_STATIC"][..]),
        ("twolame", &["-DLIBTWOLAME_STATIC"][..]),
        ("libzmq", &["-DZMQ_STATIC"][..]),
        (
            "libaribcaption",
            &["-DARIBCC_STATIC_DEFINE", "-DARIBCC_STATIC"][..],
        ),
        (
            "librabbitmq",
            &["-DLIBRABBITMQ_STATIC", "-DAMQP_STATIC"][..],
        ),
        ("openal", &["-DAL_LIBTYPE_STATIC"][..]),
    ] {
        pkgcfg::cflags_private(name, flags);
    }
    // openal.pc 的 -lOpenAL32 指 DLL；装的只有 libopenal.a
    // openal.pc's -lOpenAL32 points at the DLL; only libopenal.a exists
    let oapc = pcdir.join("openal.pc");
    if oapc.is_file() {
        let c = fsx::read(&oapc);
        if c.contains("-lOpenAL32") {
            let _ = std::fs::write(&oapc, c.replace("-lOpenAL32", "-lopenal"));
        }
    }
    // librabbitmq.pc 的游离 "-l"（"-l -lssl -lcrypto" → gcc 去找 lib-lssl）
    // librabbitmq.pc's stray "-l" ("-l -lssl -lcrypto" makes gcc look for
    // lib-lssl)
    let rmq = pcdir.join("librabbitmq.pc");
    if rmq.is_file() {
        let c = fsx::read(&rmq);
        let out = c.replace(" -l -l", " -l").replace("-l-l", "-l");
        if out != c {
            let _ = std::fs::write(&rmq, out);
        }
    }
    // -l<名>.<纯数字> 旗标＝ELF soname 漏进 MinGW 包装的回归（实证
    // pacman rabbitmq-c 0.18.1 的 Libs 写成 -lrabbitmq.4，而归档只有
    // librabbitmq.{a,dll.a}——ld 直接 cannot find；此类泄漏会随包升级
    // 复发于任何包，按族修）。判定：.N 变体归档不存在且基名归档存在
    // 时归一回基名；变体真存在的（libfoo.4.{a,dll.a}）原样保留 /
    // a "-l<name>.<digits>" flag is an ELF soname leaked into the
    // MinGW packaging (observed: pacman rabbitmq-c 0.18.1 ships
    // Libs: -lrabbitmq.4 while only librabbitmq.{a,dll.a} exist — ld
    // fails outright; this leak family recurs on any package bump, so
    // heal it generically). Rewrite to the base name when the
    // .N-variant archive is absent but the base one exists; keep the
    // flag when a real libfoo.4.{a,dll.a} resolves it
    for pcf in [&pcdir, &sharepc]
        .into_iter()
        .flat_map(|d| fsx::walk(d))
        .filter(|p| p.extension().map(|x| x == "pc").unwrap_or(false))
    {
        let c = fsx::read(&pcf);
        let mut out = String::with_capacity(c.len());
        let mut changed = false;
        for tok in c.split_inclusive(char::is_whitespace) {
            let (t, tail) = tok.split_at(tok.trim_end().len());
            let mut rep = t.to_string();
            if let Some(n) = t.strip_prefix("-l").filter(|n| !n.starts_with(':'))
                && let Some((base, ver)) = n.rsplit_once('.')
            {
                let has_ver = libdir.join(format!("lib{n}.a")).is_file()
                    || libdir.join(format!("lib{n}.dll.a")).is_file();
                let has_base = libdir.join(format!("lib{base}.a")).is_file()
                    || libdir.join(format!("lib{base}.dll.a")).is_file();
                if !base.is_empty()
                    && !ver.is_empty()
                    && ver.chars().all(|ch| ch.is_ascii_digit())
                    && !has_ver
                    && has_base
                {
                    rep = format!("-l{base}");
                }
            }
            changed |= rep != t;
            out.push_str(&rep);
            out.push_str(tail);
        }
        if changed {
            log::log(&format!(
                "patched {}: normalized soname-leaked -l flag",
                pcf.file_name().unwrap().to_string_lossy()
            ));
            let _ = std::fs::write(&pcf, out);
        }
    }
    // libjxl_cms.a 的对象带 dllimport 过的 hwy 调用——真 hwy 归档必须在
    // 链接里 / libjxl_cms.a's objects carry dllimport'd hwy calls — the
    // real hwy archive must be in the link
    pkgcfg::require("libjxl", &["libhwy"]);

    // ---- Libs.private 系统库补齐 / Libs.private system-lib top-ups
    // 上游 .pc 忘写 C++ 运行时 / upstream .pc forgets the C++ runtime
    pkgcfg::libs_private("lensfun", &[&e.cxxrt]);
    pkgcfg::libs_private("libaribcaption", &[&e.cxxrt]);
    // DirectWrite 文本渲染器自己的系统库 / the DirectWrite renderer's own
    // system libs
    pkgcfg::libs_private(
        "libaribcaption",
        &["-ldwrite", "-ld2d1", "-lwindowscodecs", "-luuid", "-lole32"],
    );

    // OpenMP 运行时探测（提取成 ensure_gomp_probe：ffmpeg 配置阶段是
    // 独立进程，e.gomp 在 fixup 里的结果带不过进程边界，那边要自己
    // 再探一次）/ OpenMP runtime probe (extracted into
    // ensure_gomp_probe: the ffmpeg configure stage is a separate
    // process — the result probed here cannot cross the process
    // boundary and that side must probe for itself)
    ensure_gomp_probe();
    let gomp = e.gomp.read().unwrap().clone();
    // pacman .pc 里字面 -lgomp 在 clangarm64 上无物可满足——改写成探测
    // 到的运行时 / literal -lgomp in pacman .pc files is unsatisfiable on
    // clangarm64 — rewrite to the probed runtime
    if gomp != "-lgomp" {
        for pc in fsx::walk(&pcdir) {
            if pc.extension().map(|x| x == "pc").unwrap_or(false) {
                let c = fsx::read(&pc);
                if c.contains("-lgomp") {
                    let out: Vec<String> = c
                        .split(' ')
                        .map(|w| {
                            if w == "-lgomp" {
                                gomp.clone()
                            } else {
                                w.to_string()
                            }
                        })
                        .collect();
                    let _ = std::fs::write(&pc, out.join(" "));
                }
            }
        }
    }
    if !gomp.is_empty() {
        for name in ["soxr", "vidstab", "tesseract"] {
            pkgcfg::libs_private(name, &[&gomp]);
        }
    }
    // librist 的 PSK crypto 调 mbed*；-l: 钉住精确静态归档，避免 .dll.a
    // 给每个 exe 种 DLL 导入 / librist's PSK crypto calls mbed*; -l: pins
    // the exact static archive so no .dll.a plants DLL imports
    pkgcfg::libs_private(
        "librist",
        &["-l:libmbedtls.a", "-l:libmbedx509.a", "-l:libmbedcrypto.a"],
    );
    // libssh 的 TLS 后端 + socket/CryptoAPI/iphlpapi/pthread / libssh's TLS
    // backend plus socket/CryptoAPI/iphlpapi/pthread
    pkgcfg::libs_private(
        "libssh",
        &[
            "-lssl",
            "-lcrypto",
            "-lz",
            "-lws2_32",
            "-lcrypt32",
            "-lbcrypt",
            "-liphlpapi",
            "-lpthread",
        ],
    );
    // libzmq 的 socket 代码要 winsock / libzmq's socket code wants winsock
    pkgcfg::libs_private("libzmq", &["-lws2_32", "-lrpcrt4"]);
    // OpenAL win32 后端的 COM/mm API + avrt / OpenAL's win32 backend COM/mm
    // APIs plus avrt
    pkgcfg::libs_private("openal", &["-lole32", "-luuid", "-lwinmm", "-lavrt"]);
    // libplacebo 探测需基础 SPIRV-Tools 归档（opt 旗标字面量躺在它 .pc
    // 里的情形）/ libplacebo's probe needs the base SPIRV-Tools archive
    // (covers opt flags literal in its .pc)
    pkgcfg::libs_private("libplacebo", &["-lSPIRV-Tools"]);
    // tesseract 经 libarchive 读、libcurl 发帖——Requires 让两棵树都解析
    // tesseract reads via libarchive and posts through libcurl — Requires
    // resolves both trees
    pkgcfg::requires_private("tesseract", &["libcurl", "libarchive"]);
    // harfbuzz 循环：字面旗标不去重，落在 -lfreetype 之后才能解析回指
    // / the harfbuzz circle: a literal flag is not dedup'd and lands after
    // -lfreetype where the back-reference resolves
    pkgcfg::libs_private("freetype2", &["-lharfbuzz"]);
    // vendored 自建 glib 的上游 meson .pc 缺 MSYS2 打过补丁的系统库集合
    // / the vendored self-built glib's upstream meson .pc lacks MSYS2's
    // patched system-lib set
    pkgcfg::libs_private(
        "gio-2.0",
        &["-lintl", "-lshlwapi", "-ldnsapi", "-liphlpapi", "-lws2_32"],
    );
    // -latomic 探测：clangarm64 没有独立 libatomic.a（原子内建收进
    // compiler-rt），写死的 -latomic 让 lld 直接报 unable to find
    // library——-print-file-name 判真伪（gcc/clang 都支持）；解析不到
    // 就从 .pc 剥掉字面值并跳过 glib-2.0 的补录 / probe -latomic:
    // clangarm64 has no standalone libatomic.a (the atomic builtins live
    // inside compiler-rt) and a hardcoded -latomic makes lld fail with
    // "unable to find library" — -print-file-name decides (supported by
    // gcc and clang alike); when unresolvable, strip literal tokens
    // from .pc files and skip the glib-2.0 top-up
    let atomic = sys::capture(&e.cc, &["-print-file-name=libatomic.a"], &e.work)
        .map(|p| std::path::Path::new(p.trim()).is_file())
        .unwrap_or(false);
    if !atomic {
        for pc in fsx::walk(&pcdir) {
            if pc.extension().map(|x| x == "pc").unwrap_or(false) {
                let c = fsx::read(&pc);
                if c.contains("-latomic") {
                    let out: Vec<String> = c
                        .split(' ')
                        .filter(|w| *w != "-latomic")
                        .map(String::from)
                        .collect();
                    let _ = std::fs::write(&pc, out.join(" "));
                    log::log(&format!(
                        "patched {}: dropped -latomic (no libatomic.a in toolchain)",
                        pc.file_name().unwrap().to_string_lossy()
                    ));
                }
            }
        }
    }
    if atomic {
        pkgcfg::libs_private("glib-2.0", &["-lintl", "-latomic", "-lm"]);
    } else {
        pkgcfg::libs_private("glib-2.0", &["-lintl", "-lm"]);
    }
    pkgcfg::libs_private("gobject-2.0", &["-lintl"]);
    pkgcfg::libs_private("gmodule-no-export-2.0", &["-lintl"]);
    // shaderc_combined 漏了自己对象要的 SPIRV-Tools + glslang 树（MSYS2
    // 不发 glslang.pc）/ shaderc_combined omits the SPIRV-Tools + glslang
    // tree its own objects need (MSYS2 ships no glslang.pc)
    for name in ["shaderc_combined", "shaderc"] {
        pkgcfg::libs_private(
            name,
            &[
                "-lSPIRV-Tools-opt",
                "-lSPIRV-Tools",
                "-lglslang",
                "-lSPIRV",
                "-lglslang-default-resource-limits",
            ],
        );
    }

    // ---- .pc 共享构建残留清理 / clean shared-build leftovers out of .pc
    //  * lib*.dll.a 字面路径（任意前缀写法）→ 静态兄弟在就改过去
    //  * -lgcc_s token → -static 下死重（解析出 libgcc_s.dll.a 导入）
    //  * literal lib*.dll.a paths (any prefix spelling) -> rewrite to the
    //    static sibling when it exists
    //  * -lgcc_s tokens -> dead weight under -static (they resolve to the
    //    libgcc_s.dll.a import lib)
    // deps 前缀 + env 前缀两棵 pkgconfig 树都扫：pacman 装的 .pc
    // 住在 env 前缀——旧补丁时代剥运算符的坏文件正是在那里随
    // env 缓存续命（gdk-pixbuf-2.0/cairo 的 Requires 裸版本对
    // 就是这么来的）/ scan BOTH pkgconfig trees — the deps prefix
    // AND the env prefix: pacman-installed .pc files live in the
    // env prefix, which is exactly where the sed-era operator
    // stripping damage hides and rides the env cache
    // (gdk-pixbuf-2.0/cairo bare `mod ver` Requires pairs)
    let envpc = [
        PathBuf::from(&e.env_prefix).join("lib/pkgconfig"),
        PathBuf::from(&e.env_prefix).join("share/pkgconfig"),
    ];
    let mut pcfiles: Vec<PathBuf> = Vec::new();
    for d in [&pcdir, &sharepc, &envpc[0], &envpc[1]] {
        for p in fsx::walk(d) {
            if p.extension().map(|x| x == "pc").unwrap_or(false) {
                pcfiles.push(p);
            }
        }
    }
    for pcf in &pcfiles {
        let c = fsx::read(pcf);
        let mut out = c.clone();
        // 先愈合 Requires 行被旧补丁剥掉的 >= 运算符——坏文件随
        // deps 快照/env 缓存每轮原样恢复，不每趟修就一直坏 /
        // heal the >= operators the older patcher stripped out of
        // Requires lines first — the damaged files are restored
        // verbatim from the deps snapshot/env cache every run, so
        // they stay broken unless re-healed every pass
        let healed = pkgcfg::heal_req_ops(&out);
        if healed != c {
            log::log(&format!(
                "patched {}: restored stripped Requires operators",
                pcf.file_name().unwrap().to_string_lossy()
            ));
            out = healed;
        }
        // 剥 libtool 泄漏进 Libs 的 -R rpath 记号——pacman 新装的
        // .pc 每轮原样落地（实证：zvbi 0.2.47 的 `-R/ucrt64/lib`
        // 被 gcc 驱动拒绝，ffmpeg configure 探测暴毙、零退化防线
        // 终止构建；Windows 本无 rpath 概念，剥除永远安全）/
        // strip libtool-leaked -R rpath tokens from Libs — pacman's
        // freshly installed .pc files land verbatim every run
        // (observed: zvbi 0.2.47's `-R/ucrt64/lib` is rejected by the
        // gcc driver, killing ffmpeg configure's probe and with it the
        // build at the zero-degradation gate; Windows has no rpath
        // concept, so stripping is always safe)
        let stripped = pkgcfg::strip_rpath_flags(&out);
        if stripped != out {
            log::log(&format!(
                "patched {}: stripped -R rpath flags",
                pcf.file_name().unwrap().to_string_lossy()
            ));
            out = stripped;
        }
        // 收集形如 lib*.dll.a 的 basename（任意路径前缀）/ collect
        // lib*.dll.a basenames under any prefix spelling
        let mut bases: Vec<String> = Vec::new();
        for w in c.split_whitespace() {
            let b = w.rsplit('/').next().unwrap_or(w);
            if b.starts_with("lib") && b.ends_with(".dll.a") {
                bases.push(b.to_string());
            }
        }
        bases.sort();
        bases.dedup();
        // 静态兄弟要到该 .pc 所属前缀的 lib 里找：<P>/lib|share/
        // pkgconfig/x.pc → <P>/lib（env 前缀的 pacman .pc 查 deps
        // libdir 既会漏判也会误判）/ resolve the static sibling in
        // the lib dir of THIS .pc's own prefix:
        // <P>/lib|share/pkgconfig/x.pc -> <P>/lib (looking up an
        // env-prefix pacman .pc in the deps libdir would both miss
        // and misfire)
        let own_lib = pcf.parent().and_then(|d| d.parent()).map(|d| {
            if d.ends_with("share") {
                d.parent().unwrap().join("lib")
            } else {
                d.to_path_buf()
            }
        });
        for b in bases {
            let sta = format!("{}.a", b.trim_end_matches(".dll.a"));
            if own_lib
                .as_ref()
                .map(|l| l.join(&sta).is_file())
                .unwrap_or(false)
            {
                out = out.replace(&b, &sta);
                log::log(&format!(
                    "patched {}: {b} -> {sta}",
                    pcf.file_name().unwrap().to_string_lossy()
                ));
            }
        }
        if out.contains("-lgcc_s") {
            out = out
                .split(' ')
                .filter(|w| *w != "-lgcc_s")
                .collect::<Vec<_>>()
                .join(" ");
            log::log(&format!(
                "patched {}: dropped -lgcc_s (libgcc_s_seh import lib)",
                pcf.file_name().unwrap().to_string_lossy()
            ));
        }
        if out != c {
            let _ = std::fs::write(pcf, out);
        }
    }

    // aribcc_config.h 烤死的 ARIBCC_SHARED_LIBRARY define——两种形态
    // （原始+旧 sed 破坏过的）都改写成干净注释 / the baked
    // ARIBCC_SHARED_LIBRARY define — both shapes (pristine and an older
    // sed's mangled one) rewrite to a clean comment
    let acfg = e.prefix_win.join("include/aribcaption/aribcc_config.h");
    if acfg.is_file() {
        let c = fsx::read(&acfg);
        let mut out = String::with_capacity(c.len());
        for l in c.lines() {
            if l.starts_with("#define ARIBCC_SHARED_LIBRARY") {
                out.push_str(&format!("/* {l} disabled for the static link */\n"));
            } else if l.starts_with("/* #define ARIBCC_SHARED_LIBRARY") {
                out.push_str("/* ARIBCC_SHARED_LIBRARY disabled for the static link */\n");
            } else {
                out.push_str(l);
                out.push('\n');
            }
        }
        if out != c {
            let _ = std::fs::write(&acfg, out);
            log::log("patched aribcc_config.h: dropped baked ARIBCC_SHARED_LIBRARY define");
        }
    }
    // libvvenc.pc 的 interface_libs-NOTFOUND 占位符 / libvvenc.pc's
    // interface_libs-NOTFOUND placeholder
    let vvenc = pcdir.join("libvvenc.pc");
    if vvenc.is_file() {
        let c = fsx::read(&vvenc);
        if c.contains("interface_libs-NOTFOUND") {
            let _ = std::fs::write(&vvenc, c.replace("interface_libs-NOTFOUND", ""));
        }
    }
    // whisper.cpp 的 ggml 归档没有 lib 前缀——复制成 lib<name>.a
    // whisper.cpp's ggml archives lack the lib prefix — copy to lib<name>.a
    for gg in fsx::walk(&libdir) {
        let name = gg.file_name().unwrap().to_string_lossy().to_string();
        if name.starts_with("ggml") && name.ends_with(".a") {
            let dst = libdir.join(format!("lib{name}"));
            if !dst.is_file() && std::fs::copy(&gg, &dst).is_ok() {
                log::log(&format!("renamed {name} -> lib{name} for -l resolution"));
            }
        }
    }

    // libzmq 的 external/sha1 与 libssh.a 的 md_crypto 撞通用名——改 zmq
    // 副本的名字，通用命名空间归 libssh / libzmq's external/sha1 collides
    // with libssh.a's md_crypto on the generic names — rename zmq's copies
    // and leave the generic namespace to libssh
    let zmq_a = libdir.join("libzmq.a");
    if zmq_a.is_file() && sys::which(&t.objcopy).is_some() {
        // 幂等闸：objcopy/ranlib 无条件重写归档（mtime bump 会让 deps
        // 差集每轮报脏）——先看符号面里还有没有未改的 sha1_* 定义，改名
        // 过的归档整段跳过（纯 Rust 扫描替代 nm）/ idempotence gate:
        // objcopy/ranlib rewrite the archive unconditionally (the
        // mtime bump would dirty the deps delta every run) — only run
        // while the symbol surface still shows an un-renamed sha1_*
        // definition; an already-renamed archive skips the whole block
        // (pure-Rust scan replaces nm)
        let needs = scan_lib(&zmq_a)
            .all_defs
            .iter()
            .any(|s| ["sha1_init", "sha1_pad", "sha1_loop", "sha1_result"].contains(&s.as_str()));
        if needs {
            for s in ["sha1_init", "sha1_pad", "sha1_loop", "sha1_result"] {
                let _ = sys::run(
                    &t.objcopy,
                    &[
                        "--redefine-sym",
                        &format!("{s}=zmq_{s}"),
                        &zmq_a.to_string_lossy(),
                    ],
                    &e.work,
                );
            }
            let _ = sys::run(&t.ranlib, &[&zmq_a.to_string_lossy()], &e.work);
        }
    }

    // ---- __imp_* shim 注入 / __imp_* shim injection
    // 对象里烤了 dllimport 调用（__imp_<sym> 引用）的归档用 cflag 修不了
    // ——对每个引用往拥有裸 <sym> 定义的归档注入 `void *__imp_<sym> =
    // &<sym>` 小成员。整归档一条 __imp_ 定义即标为导入库（跳过注入）。
    // Archives whose objects baked dllimport'd calls can't be fixed with
    // cflags — for each ref inject `void *__imp_<sym> = &<sym>` into the
    // archive owning the plain <sym> def. A single __imp_ definition marks
    // a whole archive as an import lib (never injected).
    {
        log::log("scanning archives for unresolved __imp_* references");
        let ts = Instant::now();
        let ars: Vec<PathBuf> = fsx::walk(&libdir)
            .into_iter()
            .filter(|p| p.extension().map(|x| x == "a").unwrap_or(false))
            .collect();
        // 纯 Rust 符号扫描（零 spawn；旧版 ~300 归档 × nm spawn ≈ 分钟级）
        // → need/def/implib 三集合 / pure-Rust symbol scan (zero spawns;
        // the old version paid ~300 nm spawns ≈ minutes) -> the
        // need/def/implib sets
        let mut need: HashSet<String> = HashSet::new();
        let mut implib: HashSet<String> = HashSet::new();
        let mut implib_syms: HashSet<String> = HashSet::new();
        let mut prov: HashMap<String, HashSet<String>> = HashMap::new();
        // 链接行必有真 implib 的 DLL 集合：kernel32/msvcrt 由 gcc specs
        // 恒带，其余看全前缀 .pc 的 -l token（Libs+Libs.private——
        // --pkg-config-flags=--static 让两边都上链接行）/ the DLL set
        // whose real import libs are guaranteed on link lines:
        // kernel32/msvcrt ride gcc's default specs, the rest are read
        // off -l tokens across every .pc in the prefix (Libs +
        // Libs.private — --pkg-config-flags=--static puts both on the
        // link line)
        let mut linked: HashSet<String> = ["kernel32", "msvcrt"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // 复用上面收好的 pcfiles——同一份 .pc 集合，不重复 walk 目录 /
        // reuse the pcfiles collected above — same .pc set, no second
        // directory walk
        for pcf in &pcfiles {
            for tok in fsx::read(pcf).split_whitespace() {
                if let Some(x) = tok.strip_prefix("-l") {
                    // "-l:libX.a" 写法归一回基名 X / normalize the
                    // "-l:libX.a" spelling back to base X
                    let b = x
                        .strip_prefix(':')
                        .and_then(|f| f.strip_prefix("lib"))
                        .and_then(|f| f.strip_suffix(".a"))
                        .map(|f| f.strip_suffix(".dll").unwrap_or(f).to_string())
                        .unwrap_or_else(|| x.to_string());
                    linked.insert(b);
                }
            }
        }
        for la in &ars {
            let a = la.file_name().unwrap().to_string_lossy().to_string();
            let mut s = scan_lib(la);
            // rustc 系 fat staticlib 的内嵌导入库成员剥除：归档同时持有
            // 普通对象与整套 vendor 的 dlltool 导入成员时（实证
            // librsvg-2.a 带着 ~26k 个 user32/gdi32/ws2_32/iphlpapi/
            // shlwapi 等的桩+头+尾，含 4 份重复——内嵌成员占比高达
            // 77%，按占比判会误杀），内嵌 gio/glib/cairo 对象的
            // __imp_X 引用在同册内被这些桩就地满足——它们的 .idata$5
            // 槽在最终 exe 里落进没有任何导入描述符 FirstThunk 覆盖
            // 的死区：装载器只重写描述符区间内的槽，死区槽残留链接期
            // 的名称表 RVA（实证 ffplay.exe 24 个死槽：
            // CreateWindowExW 槽内容 0x0ffdf7aa 是名字串中段，
            // SDL_CreateWindow→WIN_CreateWindow 首条 call *%r15
            // 跳进去即段错误——ffplay 播放任何流都崩）。剥除后引用
            // 顺延到链接顺序靠后的真 implib，IAT 正常绑定。
            // 门控三道：
            //  1) 非 implib 成员 ≥50——真导入库（libuser32.a、*.dll.a、
            //     libicu.a）自身几乎全是桩、普通对象寥寥，按绝对量区分
            //     而非占比（77% 内嵌占比会让占比判误杀 fat lib）；
            //  2) 成员基名 ≠ 归档自身 implib 基名——libX.a 永远保自家
            //     X 桩，只剥它混入的外来桩；
            //  3) 基名 ∈ linked——链接行必有真 implib 的家族才剥；
            //     rustc vendor 的 api-ms-win-*/bcryptprimitives 桩
            //     既没有对应 implib 文件也没有 .pc 发 -l，剥了就是
            //     undefined，按名保留；非 dlltool 命名的 vendor 成员
            //     同样不动。
            // / strip import-library members embedded inside rust-style
            // fat staticlibs: when an archive holds regular objects AND
            // a whole vendored dlltool import set (empirical: ~26k
            // user32/gdi32/ws2_32/iphlpapi/shlwapi stubs+heads+tails in
            // librsvg-2.a, in 4 copies — a 77% share that any ratio test
            // would wrongly call "a real import lib"), embedded
            // gio/glib/cairo objects' __imp_X refs get satisfied
            // intra-archive — the stubs' .idata$5 slots land in a dead
            // zone no import descriptor's FirstThunk covers in the
            // final exe. The loader only rewrites slots inside
            // descriptor runs, so a dead slot keeps its link-time
            // name-table RVA (empirical: 24 dead slots in ffplay.exe —
            // CreateWindowExW's held 0x0ffdf7aa, mid-name-string — and
            // SDL_CreateWindow -> WIN_CreateWindow's first `call *%r15`
            // segfaulted into it; every stream/file playback crashed).
            // Stripping the embedded providers lets the refs resolve at
            // real implibs later on the line so the IAT binds normally.
            // Three gates:
            //  1) >=50 non-implib members — real import libs
            //     (libuser32.a, *.dll.a, libicu.a) are nearly pure stubs
            //     with a handful of aux objects, so count absolute
            //     non-implib members rather than a ratio (a fat lib's
            //     77% embedded share defeats any ratio test);
            //  2) member base != the archive's own implib base —
            //     libX.a always keeps its own X stubs, only foreign
            //     stubs it picked up are candidates;
            //  3) base ∈ linked — only families whose real implibs are
            //     guaranteed on link lines get stripped; rustc-vendored
            //     api-ms-win-*/bcryptprimitives stubs have no implib
            //     file and no .pc -l so they stay (undefined refs
            //     otherwise), as does any vendored member whose name
            //     doesn't parse as dlltool
            let own_base = a
                .strip_prefix("lib")
                .and_then(|n| n.strip_suffix(".a"))
                .map(|n| n.strip_suffix(".dll").unwrap_or(n).to_string());
            let nonimp = s.mems.len().saturating_sub(s.imp_members.len());
            if !s.imp_members.is_empty() && nonimp >= 50 {
                let drops: HashSet<&str> = s
                    .imp_members
                    .iter()
                    .filter(|n| {
                        implib_base(n)
                            .map(|b| {
                                linked.contains(&b)
                                    && own_base.as_ref().map(|o| &b != o).unwrap_or(true)
                            })
                            .unwrap_or(false)
                    })
                    .map(String::as_str)
                    .collect();
                if !drops.is_empty() {
                    let n = drops.len();
                    let out = coff::write_filtered(&s.data, &mut |m: &coff::Member| {
                        !drops.contains(m.name.as_str())
                    });
                    drop(drops);
                    // 重写产物落同目录临时名再 rename——跨盘 rename 会
                    // 败 / the rewrite lands on a same-dir temp name
                    // before rename — cross-volume renames fail
                    let tmp = la.with_file_name(format!("{}.striptmp", a));
                    if out.len() > 8
                        && std::fs::write(&tmp, &out).is_ok()
                        && std::fs::rename(&tmp, la).is_ok()
                    {
                        // `/` 索引未随车——ranlib 重建 / the `/` index
                        // was not carried — ranlib rebuilds it
                        let _ = sys::run(&t.ranlib, &[&la.to_string_lossy()], &e.work);
                        log::log(&format!(
                            "stripped {n} embedded import-lib member(s) from {a} \
                             (refs now resolve at real implibs — dead-IAT-slot fix)"
                        ));
                        // 剥后重扫——need/prov 必须看干净面，剥掉的 __imp_
                        // 提供者不再算数 / rescan after the strip —
                        // need/prov must see the clean surface; removed
                        // __imp_ providers no longer count
                        s = scan_lib(la);
                    } else {
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            }
            need.extend(s.need_imps.iter().cloned());
            implib_syms.extend(s.imp_defs.iter().cloned());
            if !s.imp_defs.is_empty() {
                implib.insert(a.clone());
            }
            prov.entry(a)
                .or_default()
                .extend(s.all_defs.iter().cloned());
        }
        log::log(&format!(
            "__imp_ scan: {} archive(s), {} ms",
            ars.len(),
            ts.elapsed().as_millis()
        ));
        // 归约：拥有所需裸符号的归档成为提供者（导入库除外；导入库拥有
        // 的需求仍 shim——-static 下它不被拉入）/ reduction: an archive
        // owning a needed plain sym becomes the provider (except import
        // libs; implib-owned needs still get shims — under -static the
        // import lib is never pulled)
        let mut shimmed: Vec<PathBuf> = Vec::new();
        for (a, syms) in &prov {
            if a.ends_with(".dll.a") || implib.contains(a) {
                continue;
            }
            let wants: Vec<String> = syms.intersection(&need).cloned().collect::<Vec<_>>();
            if wants.is_empty() {
                continue;
            }
            let shimc = e.work.join("shim.c");
            let shimo = e.work.join("shim.o");
            // -fno-builtin -w：clang 把 printf/scanf/sprintf 家族认作内建
            // 函数，extern char <名>[] 声明成数组会撞 "redefinition as
            // different kind of symbol" 硬错——gcc 容忍、clangarm64 直接
            // 拒，整归档的 shim 连坐清空。关掉内建认知并压掉诊断噪音
            // / -fno-builtin -w: clang knows the printf/scanf/sprintf
            // family as builtins, so declaring extern char <name>[] hits
            // a hard "redefinition as different kind of symbol" error —
            // gcc tolerates it, clangarm64 refuses outright and the
            // whole archive's shims went down with it. Drop builtin
            // knowledge and hush the diagnostic noise
            let compile_shim = |body: &str| -> bool {
                let _ = fsx::write(&shimc, body);
                sys::run(
                    &e.cc,
                    &[
                        "-fno-builtin",
                        "-w",
                        "-c",
                        &shimc.to_string_lossy(),
                        "-o",
                        &shimo.to_string_lossy(),
                    ],
                    &e.work,
                )
                .unwrap_or(1)
                    == 0
            };
            let one = |s: &str| format!("extern char {s}[];\nvoid *__imp_{s} = (void*){s};\n");
            // 先整卷编译：全过就省掉逐符号 spawn（MSYS2 每 spawn
            // ~200ms）；编不过再逐符号隔离坏名字——单个编不过的名字
            // 不能让整归档的 shim 陪葬 / compile the whole union
            // first: an all-pass saves the per-symbol spawns (~200ms
            // each under MSYS2); on failure bisect per-symbol so one
            // uncompilable name can't take the whole archive's shims
            // down with it
            let mut ok: Vec<String> = Vec::new();
            let mut dropped: Vec<String> = Vec::new();
            // union 全过时 shimo 已是目标产物，后面不用再编 / when the
            // union passes wholesale, shimo is already the final
            // artifact — no recompile needed later
            let mut shim_compiled = false;
            if compile_shim(&wants.iter().map(|s| one(s)).collect::<String>()) {
                ok = wants.clone();
                shim_compiled = true;
            } else {
                for s in &wants {
                    if compile_shim(&one(s)) {
                        ok.push(s.clone());
                    } else {
                        dropped.push(s.clone());
                    }
                }
            }
            if !dropped.is_empty() {
                log::warn(&format!(
                    "impshim: {a}: dropped {} uncompilable shim symbol(s): {}",
                    dropped.len(),
                    dropped.join(" ")
                ));
            }
            let prov_a = libdir.join(a);
            if !ok.is_empty()
                && (shim_compiled || compile_shim(&ok.iter().map(|s| one(s)).collect::<String>()))
                && sys::run(
                    &t.ar,
                    &["rcs", &prov_a.to_string_lossy(), &shimo.to_string_lossy()],
                    &e.work,
                )
                .unwrap_or(1)
                    == 0
            {
                let _ = sys::run(&t.ranlib, &[&prov_a.to_string_lossy()], &e.work);
                shimmed.push(prov_a);
                log::log(&format!(
                    "injected {} __imp_* shim symbol(s) into {a}",
                    ok.len()
                ));
            }
            let _ = std::fs::remove_file(&shimc);
            let _ = std::fs::remove_file(&shimo);
        }
        // 保险闸：注入过的归档不能弄坏平凡链接；坏了全部撤回 / sanity
        // gate: injected archives must not break a trivial link — else
        // pull every shim back out
        if !shimmed.is_empty() {
            let tc = e.work.join("shimtest.c");
            let te = e.work.join("shimtest.exe");
            let _ = fsx::write(&tc, "int main(void){return 0;}\n");
            let ok = sys::run(
                &e.cc,
                &[
                    "-x",
                    "c",
                    &tc.to_string_lossy(),
                    "-static",
                    "-o",
                    &te.to_string_lossy(),
                ],
                &e.work,
            )
            .unwrap_or(1)
                == 0;
            let _ = std::fs::remove_file(&tc);
            let _ = std::fs::remove_file(&te);
            if !ok {
                log::warn(
                    "impshim: toolchain link test failed after injection — reverting all shims",
                );
                for la in &shimmed {
                    let _ = sys::run(&t.ar, &["d", &la.to_string_lossy(), "shim.o"], &e.work);
                    let _ = sys::run(&t.ranlib, &[&la.to_string_lossy()], &e.work);
                }
            }
        }
        // 覆盖核算：静态归档不提供的 need 还要看导入库收不收——kernel32/
        // msvcrt 这类 Win32 系统导入在 -static 下照常经工具链 .dll.a
        // 解析，本来就不该有静态提供者；只有两边都没有的才算真孤儿
        // / coverage accounting: a need with no static provider can still
        // be covered by an import lib — kernel32/msvcrt-class Win32
        // imports resolve through the toolchain's .dll.a under -static
        // as usual and were never meant to have a static provider; only
        // names owned by neither count as real orphans
        let mut provided: HashSet<String> = HashSet::new();
        for (a, syms) in &prov {
            if !a.ends_with(".dll.a") && !implib.contains(a) {
                provided.extend(syms.intersection(&need).cloned());
            }
        }
        let uncovered: HashSet<String> = need.difference(&provided).cloned().collect();
        let implib_covered = uncovered.intersection(&implib_syms).count();
        let orphans: Vec<String> = uncovered.difference(&implib_syms).cloned().collect();
        log::log(&format!(
            "impshim: {} need(s) — {} shimmed, {} import-lib covered, {} orphaned",
            need.len(),
            provided.len(),
            implib_covered,
            orphans.len()
        ));
        if !orphans.is_empty() {
            let mut o = orphans;
            o.sort();
            o.truncate(40);
            log::warn(&format!(
                "impshim: no provider for __imp_{} (first 40)",
                o.join(" __imp_")
            ));
        }
    }

    // librsvg vs librav1e 的 rust_eh_personality：双定义→改 rav1e 的；
    // rsvg 只引用→给弱 stub / rust_eh_personality: both define -> rename
    // rav1e's; rsvg-only-refs -> weak stub
    let rsv = libdir.join("librsvg-2.a");
    let rav = libdir.join("librav1e.a");
    if rsv.is_file() {
        // 纯 Rust 符号扫描替代逐册 nm / pure-Rust scans replace
        // per-archive nm
        let (rs, rv) = (scan_lib(&rsv), scan_lib(&rav));
        let ravd = usize::from(rv.ext_defs.contains("rust_eh_personality"));
        let rsvd = usize::from(rs.ext_defs.contains("rust_eh_personality"));
        let rsvu = usize::from(rs.undefs.contains("rust_eh_personality"));
        if ravd > 0 && rsvd > 0 {
            if redefine_syms(
                &rav,
                &[(
                    "rust_eh_personality".into(),
                    "rav1e_rust_eh_personality".into(),
                )],
                &t,
            ) > 0
            {
                log::log("renamed rust_eh_personality in librav1e.a (librsvg keeps its own)");
            } else {
                log::warn(
                    "rust_eh_personality rename failed on librav1e.a — final link may collide",
                );
            }
        } else if rsvd == 0 && rsvu > 0 {
            let c = e.work.join("ehp.c");
            let o = e.work.join("ehp.o");
            let _ = fsx::write(
                &c,
                "int __attribute__((weak)) rust_eh_personality(void){return 0;}\n",
            );
            if sys::run(
                &e.cc,
                &["-c", &c.to_string_lossy(), "-o", &o.to_string_lossy()],
                &e.work,
            )
            .unwrap_or(1)
                == 0
                && sys::run(
                    &t.ar,
                    &["rcs", &rsv.to_string_lossy(), &o.to_string_lossy()],
                    &e.work,
                )
                .unwrap_or(1)
                    == 0
            {
                log::log("added weak rust_eh_personality stub to librsvg-2.a");
            }
            let _ = std::fs::remove_file(&c);
            let _ = std::fs::remove_file(&o);
        } else {
            log::log(&format!(
                "rust_eh_personality: no action (rav1e-defs={ravd} rsvg-defs={rsvd})"
            ));
        }
    }

    // libb2 的公共 blake2b* 与 libsodium vendored 副本撞名——把交集中的
    // 每个符号在 libsodium 里改名 sodium_* / libb2's public blake2b*
    // collides with libsodium's vendored copy — rename every shared sym
    // inside libsodium to sodium_*
    let b2a = libdir.join("libb2.a");
    let soda = libdir.join("libsodium.a");
    if b2a.is_file() && soda.is_file() {
        let (sb, ss) = (scan_lib(&b2a), scan_lib(&soda));
        // 哨兵同 dedup_pairs：目标名已存在就跳过并告警 / same sentinel
        // as dedup_pairs: skip+warn when the target name already lives
        let mut pairs: Vec<(String, String)> = Vec::new();
        // 点号前缀伪符号滤除,理由同下方 dedup 对表——`.refptr.*` 是
        // 链接器合成物,改名即死 / dot-prefixed pseudo symbols filtered
        // for the same reason as the dedup pair table below — `.refptr.*`
        // is linker-synthesized; renaming it is fatal
        for s in sb
            .ext_defs
            .intersection(&ss.ext_defs)
            .filter(|s| !s.starts_with('.'))
        {
            let tgt = format!("sodium_{s}");
            if sb.ext_defs.contains(&tgt) || ss.ext_defs.contains(&tgt) {
                log::warn(&format!(
                    "dedup: skip '{s}' in libsodium.a — target '{tgt}' already defined"
                ));
                continue;
            }
            pairs.push((s.clone(), tgt));
        }
        let rc = redefine_syms(&soda, &pairs, &t);
        if rc < pairs.len() as u32 {
            log::warn(&format!(
                "dedup: only {rc}/{} shared symbols renamed in libsodium.a — final link may collide",
                pairs.len()
            ));
        }
        if rc > 0 {
            log::log(&format!(
                "renamed {rc} libb2-shared symbol(s) in libsodium.a (sodium_*)"
            ));
        }
    }

    // 共享源码/共享运行时两类"同名同码"撞名对：libxevd∩libxeve 共用
    // mc/recon 源（padding/prefetch_for_mc…，实证 x86_64 ffmpeg_g 全灭），
    // librsvg-2∩librav1e 嵌同一 rustc 的 std/alloc 单态化。交集符号在
    // 第二个归档里加后缀改名——后缀方案刻意不借任一库的 API 前缀
    // （实证：xeve_ 前缀撞上了 libxeve 自有的 xeve_alf_create，改名产物
    // 反而自相重复）；目标名已存在就跳过并告警，改名产物绝不能撞上
    // 现存符号 / two same-name same-code collision pairs from shared
    // sources / shared runtimes: libxevd∩libxeve share mc/recon sources
    // (padding, prefetch_for_mc... — empirically the x86_64 ffmpeg_g
    // link died on them) and librsvg-2∩librav1e embed one rustc's
    // std/alloc monomorphs. Intersection symbols get a suffix rename
    // inside the second archive — a suffix borrows neither library's
    // API prefix (empirical: an xeve_ prefix collided with libxeve's
    // own xeve_alf_create and the rename product duplicated itself); a
    // target name that already exists is skipped with a warning so a
    // rename can never collide with a live symbol. linux rides
    // ld --allow-multiple-definition, mac the nmedit pass in
    // extras::postfix
    // rust 三家（rsvg/rav1e/dovi）的三角撞名按对拆解：三册共有符号在
    // rav1e 里已带 _rsvgshr、在 dovi 里后带 _dovishr——第三对扫描时两
    // 边都不再是原名，天然不再相交；只剩 V∩D 对私有（不在 rsvg 的那
    // 部分）维持裸名，由 (rav1e,dovi) 行收进 dovi 后缀。同名后缀安全
    // 是因为每个 dovi 符号至多被改一次（改过的不再以裸名出现在后续
    // 交集里）/ the rust triangle (rsvg/rav1e/dovi) unrolls pairwise:
    // triple-common symbols already carry _rsvgshr in rav1e and later
    // _dovishr in dovi — by the third pair's scan neither side answers
    // to the bare name any more, so no intersection forms; only the
    // V∩D pair-private symbols (those absent from rsvg) stay bare and
    // get collected by the (rav1e,dovi) row. Reusing one suffix is safe
    // because each dovi symbol is renamed at most once (a renamed
    // symbol no longer intersects under its bare name)
    //
    // leancrypto 是 2026-12 新进链接行的入侵者：MSYS2 gnutls 3.8.14
    // 的 .pc Requires.private 添了 leancrypto（ML-KEM 等后量子算法的
    // 后端），与 libzmq Requires.private 的 libsodium 在最终静态链接
    // 相遇——leancrypto 内嵌 sodium 的 ref10 ed25519/curve25519 副本
    // （fe25519_*/ge25519_*/sc25519_*/crypto_scalarmult_curve25519*，
    // 实证双架构 ffmpeg_g/ffplay_g/ffprobe_g 三连链接全灭）；它还内嵌
    // OpenSSL 系 CPU 汇编——arm64 的 aes_v8_*/ChaCha20_ctr32_dflt 与
    // curve448 goldilocks 的 gf_* 撞上 libcrypto（实证 clangarm64
    // ld.lld 报满错误上限——扫描真档方知全集：x86_64 对应物是
    // aesni_*+gf_*）。通用命名空间留给正主：libsodium 的
    // crypto_scalarmult_curve25519* 是其公共 API（libzmq 直接消费），
    // libcrypto 是 OpenSSL 本尊——交集符号统在 leancrypto 里改名；
    // leancrypto 对外的 lc_* API 不受影响，gnutls/librist 也只吃 lc_*
    // / leancrypto is the intruder that newly entered the link line in
    // 2026-12: MSYS2 gnutls 3.8.14 added leancrypto to its .pc
    // Requires.private (the backend for ML-KEM & friends), meeting
    // libsodium (libzmq's Requires.private) in the final static link —
    // leancrypto embeds sodium's ref10 ed25519/curve25519 copies
    // (fe25519_*/ge25519_*/sc25519_*/crypto_scalarmult_curve25519* —
    // empirically all three ffmpeg/ffplay/ffprobe links died on both
    // arches); it also embeds OpenSSL-family CPU assembly — arm64
    // aes_v8_*/ChaCha20_ctr32_dflt plus the curve448 goldilocks gf_*
    // collide with libcrypto (empirically clangarm64 ld.lld hit its
    // error limit — scanning the real archives reveals the full set:
    // the x86_64 counterparts are aesni_*+gf_*). The generic namespace
    // stays with the rightful owners: crypto_scalarmult_curve25519* is
    // libsodium's public API (consumed by libzmq directly) and
    // libcrypto is OpenSSL itself — the intersection symbols get
    // renamed inside leancrypto only; its public lc_* API is
    // unaffected, and gnutls/librist consume nothing but lc_*
    //
    // (libcrypto,libgnutls) 是防患未然的潜伏对：libgnutls.a 的 x86
    // 加速路径内嵌同一套 OpenSSL 系汇编（aesni/gcm/sha*/vpaes 32 个
    // 符号），openssl 对象的实际卷入与否取决于链接次序——x86_64 实证
    // 未发但扫描实锤符号共存，一旦 MSYS2 改版翻动卷入即灭；gnutls
    // 才是内嵌外来代码的一方，改名落在它里面。arm64 上该对交集为空，
    // 扫描驱动自然空转 / (libcrypto,libgnutls) is a latent preventive
    // pair: libgnutls.a's x86 acceleration vendors the same
    // OpenSSL-family assembly (32 syms across aesni/gcm/sha*/vpaes) —
    // whether openssl's copies actually get pulled depends on link
    // order: x86_64 empirically never fired, yet the scanned archives
    // prove the symbols coexist, and any MSYS2 rebuild flipping the
    // pull kills the link; gnutls is the party embedding foreign code,
    // so the rename lands inside it. On arm64 this pair's intersection
    // is empty and the scan-driven pass idles
    //
    // 不配 leancrypto-fips 对：gnutls Requires 的是 leancrypto 本尊，
    // -fips 变体不进链接行；它与 leancrypto 是同一 API 的二选一实现
    // （交集 ~3000 符号全lc_*），即便进链接也不能靠改名共存 /
    // no leancrypto-fips pair: gnutls Requires the plain leancrypto —
    // the -fips variant never reaches the link line; it is an
    // either-or implementation of the same API (a ~3000-symbol
    // all-lc_* intersection) that could not coexist by renaming anyway
    for (a, b, suffix) in [
        ("libxevd.a", "libxeve.a", "_xevdshr"),
        ("librsvg-2.a", "librav1e.a", "_rsvgshr"),
        ("librsvg-2.a", "libdovi.a", "_dovishr"),
        ("librav1e.a", "libdovi.a", "_dovishr"),
        ("libsodium.a", "libleancrypto.a", "_lcshr"),
        ("libcrypto.a", "libleancrypto.a", "_lcshr"),
        ("libcrypto.a", "libgnutls.a", "_gnutlsshr"),
    ] {
        let (pa, pb) = (libdir.join(a), libdir.join(b));
        if !(pa.is_file() && pb.is_file()) {
            continue;
        }
        let tp = Instant::now();
        // 两册一次读档——defined/imps/逐字节去重三用（旧版每册 3 次 nm
        // + 逐成员 ar p 对比）/ one read per archive feeds the
        // defined/imps/byte-dedup consumers (the old version spent 3 nm
        // runs + per-member `ar p` compares per archive)
        let (sa, sb) = (scan_lib(&pa), scan_lib(&pb));
        // 定义集取 external（nm TDBRCSWV 白名单语义：absolute/debug/
        // 导入描述符不进）/ defined sets use externals only (the nm
        // TDBRCSWV whitelist semantics: absolute/debug/import
        // descriptors stay out)
        let (da, db) = (sa.ext_defs.clone(), sb.ext_defs.clone());
        // 第一相位：删掉 b 册里与 a 册逐字节相同的同名成员。rustc 归档
        // 都 vendor 同一套 dlltool 导入桩（api-ms-win-*.dlls*.o）——
        // `__imp_X` 是链接器合成名、不进字节表（byte rename 无处下
        // 手），import-object 成员 objcopy 也够不着；桩在两册逐字节
        // 相同，删 b 留 a，b 的引用经 a 的同名桩/系统 import lib 正常
        // 解析（实证：x86_64 三组 __imp_ 多重定义、两腿 rav1e 因
        // WaitOnAddress_rsvgshr 丢定义被 configure 判掉）。a 册按名取
        // 首份成员（`ar p`/`ar d` 对同名成员都只认首份，语义对齐）
        // / phase one: delete b members byte-identical to same-named
        // a members. Rust archives all vendor identical dlltool import
        // stubs (api-ms-win-*.dlls*.o) — `__imp_X` is a linker-
        // synthesized name absent from the byte table (nothing for a
        // byte rename to grab) and objcopy cannot reach import-object
        // members; the stubs are byte-identical across archives, so
        // deleting b's copies lets its references resolve through a's
        // same-named stub or the system import lib (empirical: three
        // __imp_ duplicate groups on x86_64, and both legs dropped
        // rav1e when WaitOnAddress_rsvgshr lost its definition). a's
        // side keeps the FIRST same-named member (`ar p`/`ar d` see
        // only the first too — same semantics)
        {
            let mut ma: HashMap<&str, (usize, usize)> = HashMap::new();
            for m in &sa.mems {
                ma.entry(m.name.as_str()).or_insert((m.off, m.len));
            }
            let mut dropped = 0u32;
            for m in &sb.mems {
                let Some(&(ao, al)) = ma.get(m.name.as_str()) else {
                    continue;
                };
                if al == m.len
                    && ao + al <= sa.data.len()
                    && m.off + m.len <= sb.data.len()
                    && sa.data[ao..ao + al] == sb.data[m.off..m.off + m.len]
                    && sys::run(&t.ar, &["d", &pb.to_string_lossy(), &m.name], &e.work).is_ok()
                {
                    dropped += 1;
                }
            }
            if dropped > 0 {
                let _ = sys::run(&t.ranlib, &[&pb.to_string_lossy()], &e.work);
                log::log(&format!(
                    "dedup: dropped {dropped} byte-identical member(s) from {b}"
                ));
            }
        }
        // `__imp_<s>` 伴随集：凡有 __imp_ 伴生的裸名 s，其定义多半在
        // import-object 成员里（thunk/描述符）——objcopy 改不动它，
        // 改名只会让引用扭向新名而定义滞留（实证 WaitOnAddress
        // _rsvgshr 丢定义）。整名跳过 / companion set of `__imp_<s>`:
        // a bare name with an __imp_ companion usually has its
        // definition inside an import-object member (thunk/descriptor)
        // — objcopy can't edit it, so renaming bends references onto
        // the new name while the definition stays behind (empirical:
        // WaitOnAddress_rsvgshr lost its home). Skip the name entirely
        let (ia, ib) = (&sa.imp_mentions, &sb.imp_mentions);
        // 点号前缀伪符号滤除：`.refptr.X` 是 mingw 伪重定位机制的
        // 链接器合成符号——每对象在 .refptr.X 段里自带一份 COMDAT
        // 定义、链接期按段名折叠合一,永不构成 multiple definition;
        // 而 objcopy --redefine-syms 只改符号表里的名字、够不着段名,
        // 改名后引用扭向新名、合成定义却永远缺席——实证 2026-12
        // ucrt64 leancrypto 全册 undefined reference to
        // `.refptr.__stack_chk_guard_lcshr`,gnutls 检测当场暴毙。
        // COFF 里用户符号绝无以点开头者,一刀切净 / filter out
        // dot-prefixed pseudo symbols: `.refptr.X` is linker-
        // synthesized mingw pseudo-relocation machinery — every object
        // carries its own COMDAT definition inside a .refptr.X section
        // and the linker folds them by section name, so they can never
        // collide; objcopy --redefine-syms rewrites only the symtab
        // entry, never the section name — after a rename the
        // references bend onto the new name while the synthesized
        // definition never materializes (empirical 2026-12 ucrt64:
        // undefined reference to `.refptr.__stack_chk_guard_lcshr`
        // across all of leancrypto, killing the gnutls check on the
        // spot). No user symbol starts with a dot in COFF — the cut is
        // total
        let shared: Vec<String> = da
            .intersection(&db)
            .filter(|s| !s.starts_with('.'))
            .cloned()
            .collect();
        let mut pairs: Vec<(String, String)> = Vec::new();
        for s in &shared {
            if ia.contains(s.as_str()) || ib.contains(s.as_str()) {
                continue;
            }
            let tgt = format!("{s}{suffix}");
            // 哨兵：目标名在任何一册已定义就跳过——改名撞名是上次事故的
            // 直接死因 / sentinel: skip when the target name is already
            // defined in either archive — a rename hitting a live name
            // is exactly what killed the last attempt
            if da.contains(&tgt) || db.contains(&tgt) {
                log::warn(&format!(
                    "dedup: skip '{s}' in {b} — target '{tgt}' already defined"
                ));
                continue;
            }
            pairs.push((s.clone(), tgt));
        }
        // 逐符号版在 ~300 符号 × ~4000 成员上 = 百万级子进程（实证
        // postfix 冻结）——批处理单趟扫过 / the per-symbol version
        // costs ~300 syms × ~4000 members ≈ millions of subprocesses
        // (empirical postfix freeze) — one batched pass instead
        let rc = redefine_syms(&pb, &pairs, &t);
        // 事后校验：改名产物必须真在 b 册里有定义——objcopy 够不着某
        // 成员时引用扭向新名而定义滞留旧名，静默产生 undefined。逐名
        // 核一遍定义集，丢定义的点名告警（归档已被改写——重新读档扫描）
        // / post-verify: every renamed name must still be defined
        // inside b — when objcopy can't reach a member the references
        // bend onto the new name while the definition stays behind,
        // silently producing undefined. Re-scan the defined set and
        // name any that lost their home (the archive was rewritten —
        // rescan from disk)
        let after = scan_lib(&pb).ext_defs;
        let lost: Vec<&String> = pairs
            .iter()
            .map(|(_, n)| n)
            .filter(|n| !after.contains(n.as_str()))
            .collect();
        if !lost.is_empty() {
            log::warn(&format!(
                "dedup: {} renamed symbol(s) lost their definition in {b} (unprocessable member? index staleness?): {}",
                lost.len(),
                lost.iter()
                    .take(8)
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if rc < pairs.len() as u32 {
            log::warn(&format!(
                "dedup: only {rc}/{} shared symbols renamed in {b} — final link may collide",
                pairs.len()
            ));
        }
        if rc > 0 {
            log::log(&format!(
                "renamed {rc} {a}-shared symbol(s) in {b} (*{suffix})"
            ));
        }
        log::log(&format!(
            "dedup pair {a}∩{b}: {} ms",
            tp.elapsed().as_millis()
        ));
    }

    // pacman 的 librsvg-2.a 是 rust staticlib——把构建时链接的 C 原生
    // 库整包内嵌，含一份未打补丁的 glib ~2.90：其中
    // gwin32appinfo.c.obj 携带 win32 appinfo 注册表扫描线程
    // （runner 上 SHLoadIndirectString 的 MRT 栈跳堆地址，回溯坐实
    // grab_registry_string；自家 stub 过的 libgio-2.0.a 根本轮不
    // 上——内嵌副本抢先满足全部 gio 符号）。把这个成员（5 份重复，
    // ar d 每趟只删首个同名）从归档里删净：appinfo 相关引用全部回
    // 落到 stub 版 libgio-2.0.a——watcher 线程照起但
    // update_registry_data 空转、GAppInfo API 返回空表（ffmpeg 本
    // 就不用它）/ pacman's librsvg-2.a is a rust staticlib — it
    // embeds every native C library it linked, including an
    // unpatched glib ~2.90: gwin32appinfo.c.obj carries the win32
    // appinfo registry-scan thread (its SHLoadIndirectString MRT
    // path jumps into a heap address on runners — the grab_registry_
    // string frames confirmed it; our stubbed libgio-2.0.a never
    // even gets pulled because the embedded copy satisfies all gio
    // symbols first). Delete that member from the archive (5
    // duplicate copies — each `ar d` pass removes only the first
    // same-named member): appinfo references fall back to the
    // stubbed libgio-2.0.a — the watcher still spawns but
    // update_registry_data is a no-op and the GAppInfo APIs return
    // empty (ffmpeg never uses them anyway)
    let rsvg = libdir.join("librsvg-2.a");
    if rsvg.is_file() {
        let mut n = 0u32;
        for _ in 0..8 {
            // 每趟 `ar d` 后归档已变——重新读档查成员表（纯 Rust，
            // 替代 `ar t` spawn）/ the archive changes every `ar d`
            // pass — re-read the member table each round (pure Rust,
            // replaces the `ar t` spawn)
            let has = std::fs::read(&rsvg)
                .map(|d| {
                    coff::members(&d)
                        .iter()
                        .any(|m| m.name == "gwin32appinfo.c.obj")
                })
                .unwrap_or(false);
            if !has {
                break;
            }
            if sys::run(
                &t.ar,
                &["d", &rsvg.to_string_lossy(), "gwin32appinfo.c.obj"],
                &e.work,
            )
            .unwrap_or(1)
                != 0
            {
                break;
            }
            n += 1;
        }
        if n > 0 {
            let _ = sys::run(&t.ranlib, &[&rsvg.to_string_lossy()], &e.work);
            log::log(&format!(
                "dropped {n} embedded gwin32appinfo.c.obj member(s) from librsvg-2.a \
                 (appinfo references now resolve to the stubbed libgio-2.0.a)"
            ));
        }
    }

    // kvazaar.pc 缺上游配方自己加的静态链接位 / kvazaar.pc lacks the
    // static-linkage bits its own upstream recipe adds
    let kvz = pcdir.join("kvazaar.pc");
    if kvz.is_file() && !fsx::read(&kvz).contains("KVZ_STATIC_LIB") {
        let _ = fsx::append_line(&kvz, "Cflags.private: -DKVZ_STATIC_LIB");
        let _ = fsx::append_line(&kvz, "Libs.private: -lpthread");
        log::log("patched kvazaar.pc: KVZ_STATIC_LIB + -lpthread");
    }

    // librsvg 自检：重放 FFmpeg 的 -static pkg-config 链接探测，失败直接
    // 给出缺包/未解析符号 / librsvg self-check: replay FFmpeg's -static
    // pkg-config link probe so a failure names the missing package or the
    // unresolved symbols
    if pkgcfg::exists("librsvg-2.0") {
        if let Ok(plibs) = pkgcfg::libs_static("librsvg-2.0") {
            let c = e.work.join("rsvgprobe.c");
            let x = e.work.join("rsvgprobe.exe");
            let er = e.work.join("rsvgprobe.err");
            let _ = fsx::write(
                &c,
                "extern char rsvg_handle_new_from_data;\nint main(void){return (char*)&rsvg_handle_new_from_data!=0;}\n",
            );
            // gcc/clang 都认 @file 响应文件：--libs --static 把整棵依赖
            // 树摊成几百个 token，拼出的 argv 直接撞 Windows
            // CreateProcess 的 32767 字符上限——os error 206 "filename or
            // extension is too long"，进程还没 spawn 就死了。旗标落盘
            // 成响应文件后 argv 只剩一个 @路径
            // / both gcc and clang expand @file response files:
            // --libs --static flattens the whole dependency tree into
            // hundreds of tokens whose joined argv slams Windows'
            // 32767-char CreateProcess limit — os error 206 "filename or
            // extension is too long" kills the spawn before it starts.
            // Park the flags in a response file so argv is just @path
            let rsp = e.work.join("rsvgprobe.rsp");
            // 响应文件里 \ 是转义符——反斜杠路径要先翻倍；含空格的 token
            // 不支持（msys 前缀无空格）/ backslash is the escape char in
            // response files — double path separators first; space-bearing
            // tokens are unsupported (the msys prefix has none)
            let _ = fsx::write(&rsp, &plibs.replace('\\', "\\\\"));
            let args: Vec<String> = vec![
                "-static".into(),
                "-o".into(),
                x.to_string_lossy().to_string(),
                c.to_string_lossy().to_string(),
                format!("@{}", rsp.to_string_lossy()),
            ];
            let argrefs: Vec<&str> = args.iter().map(String::as_str).collect();
            // stderr 单独捕获给日志 / capture stderr for the log
            let mut cm = sys::cmd(&e.cc, &argrefs);
            cm.current_dir(&e.work);
            let res = cm.output();
            match res {
                Ok(o) if o.status.success() => {
                    log::log("librsvg self-check: pkg-config --static link resolves");
                }
                Ok(o) => {
                    log::warn("librsvg self-check FAILED — same error FFmpeg's probe will hit:");
                    let err = String::from_utf8_lossy(&o.stderr);
                    let _ = fsx::write(&er, &err);
                    for l in err.lines().take(25) {
                        log::log(&format!("    | {l}"));
                    }
                }
                Err(err) => log::warn(&format!("librsvg self-check spawn failed: {err}")),
            }
            for f in [&c, &x, &er, &rsp] {
                let _ = std::fs::remove_file(f);
            }
        }
    } else if sys::which("pkg-config").is_some() {
        log::warn("librsvg-2.0 fails pkg-config --exists:");
        // pkg-config 的诊断走 stderr 且包缺席即非零退出——sys::capture
        // 两头都踩（stderr 丢 null、非零直接 Err），明细从来打不出来；
        // 直接接管双流逐行落日志
        // pkg-config's diagnostics ride stderr and a missing package
        // means a non-zero exit — sys::capture loses on both counts
        // (stderr binned, non-zero -> Err), so the details never print.
        // Take over both streams and log them verbatim
        let mut cm = sys::cmd("pkg-config", &["--exists", "--print-errors", "librsvg-2.0"]);
        cm.current_dir(&e.work)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Ok(o) = cm.output() {
            let out = String::from_utf8_lossy(&o.stdout).replace('\r', "");
            let err = String::from_utf8_lossy(&o.stderr).replace('\r', "");
            for l in out.lines().chain(err.lines()).take(15) {
                log::log(&format!("    | {l}"));
            }
        }
        // 对 Requires 闭包逐成员点名——print-errors 含糊时这行直接给出
        // 哪个包缺席（私有成员用 --static 档探测）/ name each missing
        // member of the Requires closure outright — the answer survives a
        // vague --print-errors (private members probed at --static level)
        for (m, statik) in [
            ("glib-2.0", false),
            ("gio-2.0", false),
            ("gobject-2.0", false),
            ("gdk-pixbuf-2.0", false),
            ("cairo", false),
            ("gmodule-no-export-2.0", true),
            ("cairo-gobject", true),
            ("cairo-png", true),
            ("freetype2", true),
            ("harfbuzz", true),
            ("libxml-2.0", true),
            ("pangocairo", true),
            ("pangoft2", true),
        ] {
            let args: &[&str] = if statik {
                &["--exists", "--static", m]
            } else {
                &["--exists", m]
            };
            if sys::capture("pkg-config", args, &e.work).is_err() {
                log::log(&format!(
                    "    | missing Requires{} member: {m}",
                    if statik { ".private" } else { "" }
                ));
            }
        }
    }

    log::group_end();
    Ok(())
}

/// extras 阶段入口：恢复 deps overlay → 跑配方引擎（fixup 由引擎收尾
/// 的 postfix 工序内调，输出才进得了 extras/postfix.log）。
/// The extras stage entry: restore the deps overlay -> run the recipe
/// engine (fixup is invoked from inside the engine's trailing postfix
/// pass so its output lands in extras/postfix.log).
pub fn extras_stage() -> Result<(), String> {
    restore()?;
    crate::extras::run_all()
}

/// 差集清单 → 剔 pacman 拥有 → tar -19 → deps::publish。
/// complete = 配方表零失败走完（.extras/done + status 无 failed）；
/// dirty = 与恢复快照逐字节比对有出入（mtime 差集只是候选——postfix
/// 手术与 pacman 每轮都重写字节不变的文件）。
/// Delta manifest -> drop pacman-owned -> tar -19 ->
/// deps::publish. complete = the recipe table finished with zero failures
/// (.extras/done + no failed status lines); dirty = byte-level drift
/// from the restored snapshot (the mtime delta is only a candidate set —
/// postfix surgery and pacman rewrite identical bytes every run).
pub fn save() -> Result<(), String> {
    let e = sys::env();
    let platform = e.plat_pkg();
    let before = e.work.join("deps-before.txt");
    let stamp = e.work.join("deps-stamp");
    if !before.is_file() || !stamp.is_file() {
        log::warn(&format!(
            "no extras manifest at {:?}; nothing to publish",
            e.work
        ));
        return Ok(());
    }
    let sigv = fsx::read(&e.work.join("deps-sig"));
    if sigv.trim().is_empty() {
        log::warn("no deps signature recorded; skipping");
        return Ok(());
    }
    if sys::which("zstd").is_none() {
        log::warn("zstd missing; skipping deps publish");
        return Ok(());
    }
    let restored = fsx::read(&e.work.join("deps-restored")).trim().to_string();
    let statusf = e.prefix_win.join(".extras/status.txt");
    let status = fsx::read(&statusf);
    let complete = e.prefix_win.join(".extras/done").is_file()
        && !status.is_empty()
        && !status.lines().any(|l| l.ends_with(" failed"));
    if !deps::have_gh() {
        log::log("no GH_TOKEN/gh; deps cannot be published, skipping pack");
        return Ok(());
    }
    // 前缀差集兼当 dirty 候选集 + 上传 manifest 源 / the prefix delta is
    // the dirty candidate set and feeds the upload manifest
    let after = prefix_listing(e);
    fsx::write(&e.work.join("deps-after.txt"), &after.join("\n"))?;
    let beforeset: HashSet<String> = fsx::read(&before).lines().map(|l| l.to_string()).collect();
    let added: Vec<String> = after
        .iter()
        .filter(|l| !beforeset.contains(*l))
        .cloned()
        .collect();
    fsx::write(&e.work.join("deps-added.txt"), &added.join("\n"))?;
    // 已存在但被替换的文件：时间戳晚于 deps-stamp / already-existing files
    // that were replaced: mtime newer than deps-stamp
    let stamp_mt = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let touched: Vec<String> = fsx::find_newer(&e.prefix_win, stamp_mt);
    fsx::write(&e.work.join("deps-touched.txt"), &touched.join("\n"))?;
    // dirty 按内容不按 mtime：postfix 归档手术、.pc 补丁、shaderc 遮蔽、
    // pacman --needed 每轮都把字节不变的文件重写一遍——mtime 差集只算
    // 候选，真脏与否靠与恢复快照逐字节比对；pacman 拥有文件反正不进
    // 清单不参与判定；.extras/*（status/flags/done——每轮必重写，且
    // status.txt 在基线前被删、恒落 added）与 .deps-sig 是状态元文件
    // 也不算脏——但它们留在 added/touched 里供发布清单打包（.ok 是下轮
    // cached 的凭据，done/status 是 complete 判定的输入）/ dirty is
    // decided by content, not mtime: postfix archive surgery, .pc
    // patching, the shaderc shadow and pacman --needed all rewrite
    // byte-identical files every run — the mtime delta is a candidate
    // set only; real dirt comes from byte-comparing against the
    // restored snapshot. pacman-owned files (never in the manifest
    // anyway) don't count; .extras/* (status/flags/done — rewritten
    // every run; status.txt is deleted before the baseline so it
    // always lands in `added`) and .deps-sig are state metadata — not
    // dirt either. They stay in added/touched for the publish manifest
    // (.ok files are next run's cached evidence; done/status feed the
    // complete check)
    let is_meta = |p: &String| p.starts_with("./.extras/") || p == "./.deps-sig";
    let owned: HashSet<String> = pacman_files().into_iter().collect();
    let oldset: HashSet<String> = fsx::read(&e.work.join("deps-old-manifest.txt"))
        .lines()
        .map(|l| l.to_string())
        .collect();
    let mut cands: Vec<String> = added
        .iter()
        .chain(touched.iter())
        .filter(|p| !is_meta(p) && !owned.contains(*p))
        .filter(|p| e.prefix_win.join(p.trim_start_matches("./")).is_file())
        .cloned()
        .collect();
    cands.sort();
    cands.dedup();
    // overlay 成员从前缀里消失也算真变（快照得跟着删）/ overlay members
    // that vanished from the prefix are a real change too (the snapshot
    // must drop them)
    let afterset: HashSet<String> = after.iter().cloned().collect();
    let gone = oldset
        .iter()
        .any(|f| !is_meta(f) && !owned.contains(f) && !afterset.contains(f));
    let ran = status
        .lines()
        .any(|l| l.ends_with(" ok") || l.ends_with(" failed"));
    let mut dirty = gone;
    if !dirty && (!cands.is_empty() || ran) {
        let asset = if restored.is_empty() {
            std::path::PathBuf::new()
        } else {
            e.work.join("deps").join(&restored)
        };
        if asset.is_file() {
            // 旧快照整棵解开，逐字节复核候选——全部相同才算未变 / unpack
            // the old snapshot once and byte-verify every candidate —
            // all identical means unchanged
            let xdir = e.work.join("deps-old-x");
            fsx::rm_rf(&xdir);
            fsx::install_d(&xdir)?;
            let aposix = sys::win_to_posix(&asset, &e.msys2_root);
            let xposix = sys::win_to_posix(&xdir, &e.msys2_root);
            if sys::bash_ok(
                &format!("tar -C '{xposix}' -I zstd -xf '{aposix}'"),
                &e.work,
            )
            .is_ok()
            {
                for c in &cands {
                    let rel = c.trim_start_matches("./");
                    let oldf = xdir.join(rel);
                    let same = oldset.contains(c)
                        && oldf.is_file()
                        && match (std::fs::read(&oldf), std::fs::read(e.prefix_win.join(rel))) {
                            (Ok(o), Ok(n)) => o == n,
                            _ => false,
                        };
                    if !same {
                        dirty = true;
                        log::log(&format!("deps delta: first real change at {c}"));
                        break;
                    }
                }
            } else {
                // 旧包解不开——按真变处理 / can't unpack the old snapshot —
                // treat as changed
                dirty = true;
            }
            fsx::rm_rf(&xdir);
        } else {
            // 没有可对比的旧快照——有候选或配方跑过就当脏 / no snapshot to
            // compare against — candidates or recipe runs count as change
            dirty = !cands.is_empty() || ran;
        }
    }
    log::log(&format!(
        "deps delta: {} candidate(s), gone={gone}, dirty={dirty}",
        cands.len()
    ));
    // 反正不可能上传时跳过打包（partial 快照同样适用——字节相同就没有
    // 可发布的增量）/ skip the tar when no upload can happen (partial
    // snapshots included — identical bytes mean nothing to publish)
    if !restored.is_empty() && !dirty {
        log::log("deps prefix unchanged since restored snapshot; skipping pack+upload");
        return Ok(());
    }
    if !complete && !dirty {
        log::log("deps unchanged and incomplete; skipping pack+upload");
        return Ok(());
    }
    let mut man: Vec<String> = Vec::new();
    man.extend(added);
    man.extend(touched);
    man.extend(oldset.iter().cloned());
    // .deps-sig 在 stamp 之前写好，永不进差集——显式点名 / .deps-sig is
    // written before the stamp exists and never reaches the manifest via
    // the delta — name it explicitly
    man.push("./.deps-sig".to_string());
    man.sort();
    man.dedup();
    // 只留盘上实际存在的（旧 manifest 可能点名已消失文件）/ keep only
    // what is actually there (the old manifest may name vanished files)
    let man: Vec<String> = man
        .into_iter()
        .filter(|f| {
            let rel = f.trim_start_matches("./");
            e.prefix_win.join(rel.replace('/', "\\")).exists()
                || e.prefix_win.join(rel).exists()
                || std::fs::symlink_metadata(e.prefix_win.join(rel)).is_ok()
        })
        .collect();
    // 彻底丢掉 pacman 拥有的路径（复用上面 dirty 判定算出的 owned）/
    // drop pacman-owned paths for good (reuse `owned` from the dirty
    // check above)
    let man: Vec<String> = man.into_iter().filter(|f| !owned.contains(f)).collect();
    fsx::write(&e.work.join("deps-manifest.txt"), &man.join("\n"))?;
    log::log(&format!(
        "publishing deps overlay, {} files (complete={complete} dirty={dirty})",
        man.len()
    ));
    let tarball = e.work.join("deps-upload.tar.zst");
    let tposix = sys::win_to_posix(&tarball, &e.msys2_root);
    let mposix = sys::win_to_posix(&e.work.join("deps-manifest.txt"), &e.msys2_root);
    sys::bash_ok(
        &format!(
            "tar -C '{}' -I 'zstd -19 -T0' -cf '{}' -T '{}'",
            e.env_prefix, tposix, mposix
        ),
        &e.work,
    )?;
    deps::publish(&platform, &restored, &tarball, complete, dirty)?;
    fsx::rm_rf(&tarball);
    Ok(())
}

/// OpenMP 运行时探测：真链接依次试 -lgomp、-lomp，结果落 e.gomp。
/// e.gomp 是进程内 RwLock——ffmpeg 配置阶段是独立进程，fixup 里探到
/// 的结果带不过进程边界，windows_common::ffmpeg 因此也调本函数。
/// CLANGARM64 上 pacman 依赖把 libomp.a 放进前缀，-lomp 兜底。
/// OpenMP runtime probe: a real link tries -lgomp then -lomp, result
/// lands in e.gomp. e.gomp is an in-process RwLock — the ffmpeg
/// configure stage is a separate process, the result probed inside
/// fixup cannot cross the process boundary, and
/// windows_common::ffmpeg therefore calls this too. On CLANGARM64 a
/// pacman dep lands libomp.a, hence the -lomp fallback.
pub fn ensure_gomp_probe() {
    let e = sys::env();
    let mut gomp = e.gomp.write().unwrap();
    if !gomp.is_empty() {
        return;
    }
    let tmp = e.work.join("omp-probe.c");
    let out = e.work.join("omp-probe.exe");
    let _ = fsx::write(&tmp, "int main(void){return 0;}\n");
    for cand in ["-lgomp", "-lomp"] {
        // capture 吃掉 lld "unable to find library" 噪音——探测失败本来
        // 就是预期分支，不该像真错误一样进日志 / capture swallows lld's
        // "unable to find library" noise — a probe miss is an expected
        // branch and should not land in the log looking like a real error
        if sys::capture(
            &e.cc,
            &[&tmp.to_string_lossy(), "-o", &out.to_string_lossy(), cand],
            &e.work,
        )
        .is_ok()
        {
            *gomp = cand.to_string();
            break;
        }
    }
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&out);
    log::log(&format!(
        "OpenMP runtime probe: {}",
        if gomp.is_empty() {
            "none"
        } else {
            gomp.as_str()
        }
    ));
}

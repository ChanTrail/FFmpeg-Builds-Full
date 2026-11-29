//! extras 引擎：配方表驱动——跳过不适用平台的项，按
//! provided/cached/需构建三分支处理，跑配方、收尾 postfix、落状态文件。
//! Extras engine: drive the recipe table — skip entries that don't apply to
//! this platform, classify each as provided/cached/to-build, run recipes,
//! postfix, write status files.
//! 两处引擎约定 / Two engine conventions:
//! * FFmpeg 旗标不由配方收集——features/*.json 是旗标真源，配方表里的
//!   flags 字段只作归属记录（仍写 flags.txt 备查）
//!   FFmpeg flags are not collected from recipes — features/*.json is the
//!   flag source of truth; the table's flags field is provenance only
//!   (flags.txt still written for the record)
//! * 不跑补丁环节——先保持干净源码构建
//!   no patch phase — clean upstream sources only for now
//!
//! features 联动 / the features linkage:
//! * 配方适用性 = targets 能力门 ∩ features 意图门。旗标形如
//!   --enable-X 的配方，X 对本平台 disable（含未声明的默认关）即跳过
//!   ——构建意图只在 features yaml 一处表达，不必两处同步
//!   recipe applicability = the targets capability gate ∩ the features
//!   intent gate. A recipe whose flag reads --enable-X is skipped when
//!   X is disabled for this platform (undeclared counts as the default
//!   disable) — build intent is written once in the features yaml,
//!   no two-place synchronization
//! * flags "-" 是基础设施豁免：被别的库依赖的配方（freetype→libass、
//!   mbedtls→libssh、gnutls→libcurl…）必须扛 "-"——特性开关管的是
//!   FFmpeg 用不用它，管不到别的库链不链它。误标 --enable-X 的下场：
//!   特性一关，下游配方缺依赖暴毙
//!   flags "-" is the infrastructure exemption: recipes other libs
//!   depend on (freetype->libass, mbedtls->libssh, gnutls->libcurl...)
//!   must carry "-" — the feature switch governs whether FFmpeg uses
//!   the lib, never whether another lib links it. Mislabel one as
//!   --enable-X and disabling the feature kills the dependents

use crate::fsx;
use crate::log;
use crate::pkgcfg;
use crate::sys;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 配方表项 / recipe table entry
pub struct Recipe {
    /// 配方名（.ok 标记、状态行、工作目录共用）
    /// recipe name (shared by the .ok marker, status line and work dir)
    pub name: &'static str,
    /// 适用目标："all" | "<os>" | "<os>:<arch>"，逗号分隔
    /// targets: "all" | "<os>" | "<os>:<arch>", comma separated
    pub targets: &'static str,
    /// 构建后验收规格（check_token 集合）
    /// post-build acceptance spec (check_token set)
    pub check: &'static str,
    /// 归属的 FFmpeg 特性名（仅记录；旗标由 features.json 解析）
    /// owning FFmpeg feature name (record only; features.json resolves flags)
    pub flags: &'static str,
    /// 配方体 / recipe body
    pub run: fn(&Ctx) -> Result<(), String>,
    /// 配方所在分组文件源码（.ok 哈希输入；include_str! 注入）
    /// source of the group file the recipe lives in (.ok hash input,
    /// injected via include_str!)
    pub src: &'static str,
}

/// 配方执行上下文 / recipe execution context
pub struct Ctx {
    /// 本配方的干净工作目录 / this recipe's clean working dir
    pub wd: PathBuf,
    /// 配方名（sources 清单默认键）/ recipe name (default sources key)
    pub name: &'static str,
}

impl Ctx {
    /// 本配方的源码：sources/<os>-<arch>.yaml+common.yaml 清单解析
    /// （git 实时+CI 回退 / 固定归档），优先取预取缓存
    /// This recipe's own source: resolved from the sources/*.yaml map
    /// (git realtime+CI fallback / fixed archive), preferring the
    /// prefetch cache
    pub fn src(&self) -> Result<PathBuf, String> {
        crate::sources::materialize(&self.wd, self.name)
    }

    /// 取清单里另一个库的源码（多源配方——vulkan/lilv 栈）
    /// Materialise another library from the map (multi-source recipes —
    /// the vulkan/lilv stacks)
    pub fn src_named(&self, name: &str) -> Result<PathBuf, String> {
        crate::sources::materialize(&self.wd, name)
    }

    /// fetch_tar 到 wd/src 并返回 src 路径 / fetch_tar into wd/src
    pub fn tar(&self, url: &str, sha: Option<&str>) -> Result<PathBuf, String> {
        crate::net::fetch_tar(&self.wd, url, sha)
    }

    /// fetch_git 到 wd/src 并返回 src 路径 / fetch_git into wd/src
    pub fn git(&self, url: &str, refname: &str, sha: Option<&str>) -> Result<PathBuf, String> {
        crate::net::fetch_git(&self.wd, url, refname, sha)
    }

    /// fetch_git_commit 到 wd/src 并返回 src 路径 / fetch_git_commit into wd/src
    pub fn git_commit(&self, url: &str, sha: &str) -> Result<PathBuf, String> {
        crate::net::fetch_git_commit(&self.wd, url, sha)
    }

    /// 时间戳文件：vendored 清单的起点 / stamp file for vendored manifests
    pub fn stamp(&self) -> PathBuf {
        let p = self.wd.join(".vend-stamp");
        fsx::write(&p, "").ok();
        p
    }
}

/// extras 状态目录 <prefix>/.extras / state dir <prefix>/.extras
pub fn state_dir() -> PathBuf {
    sys::env().prefix_win.join(".extras")
}

/// extras 工作目录 <work>/extras / scratch dir <work>/extras
pub fn work_dir() -> PathBuf {
    sys::env().work.join("extras")
}

/// versions.txt：BUILDINFO "external libraries' versions" 段的数据源，
/// 每行 "name version"。住在 .extras 里随 deps 快照往返——快照恢复
/// 后直接判 cached 的配方不再构建，版本就靠这份文件续命
/// versions.txt: the data source for BUILDINFO's "external libraries'
/// versions" section — "name version" per line. Living under .extras
/// it rides the deps snapshot: recipes judged cached after a snapshot
/// restore never rebuild, and this file is what keeps their version
/// on record
fn versions_file() -> PathBuf {
    state_dir().join("versions.txt")
}

/// 读 versions.txt 为有序映射（name→version）/ read versions.txt into
/// a sorted name->version map
pub fn versions_map() -> std::collections::BTreeMap<String, String> {
    fsx::read(&versions_file())
        .lines()
        .filter_map(|l| {
            l.split_once(' ')
                .map(|(n, v)| (n.to_string(), v.trim().to_string()))
        })
        .collect()
}

/// 整表写回 versions.txt（BTreeMap 序即行序）/ write the whole map back
/// (BTreeMap order is the line order)
fn save_versions(map: &std::collections::BTreeMap<String, String>) {
    let body: String = map.iter().map(|(n, v)| format!("{n} {v}\n")).collect();
    let _ = fsx::write(&versions_file(), &body);
}

/// check 串里首个 pkg-config 模块名——file:/hdrsym:/arsym: 牌与
/// "-"/"always" 都跳过；pc 模块名从不含 ':' / first pkg-config module
/// in a check string — file:/hdrsym:/arsym: tokens and "-"/"always"
/// are skipped; a pc module name never contains ':'
fn first_pc(check: &str) -> Option<String> {
    check
        .split(',')
        .map(str::trim)
        .find(|t| !t.is_empty() && *t != "-" && *t != "always" && !t.contains(':'))
        .map(str::to_string)
}

/// check 串首个 pc 模块的 --modversion（无模块或查询失败给空串）
/// --modversion of the check string's first pc module (empty when no
/// module or the query fails)
fn pc_version(check: &str) -> String {
    first_pc(check)
        .map(|pc| pkgcfg::modversion(&pc))
        .unwrap_or_default()
}

/// 空版本串统一占位 "-"——行还在、栏不塌 / empty version strings get
/// the "-" placeholder — the row stays, the column doesn't collapse
fn non_empty(v: String) -> String {
    if v.trim().is_empty() {
        "-".into()
    } else {
        v.trim().to_string()
    }
}

/// 配方版本链：源码检出版本痕迹（预取缓存 .srcver → 配方 wd
/// .srcver，后者是 materialize 现场解析的路径）→ pc 模块版本 →
/// spec 自带版本串（钉住的 ref/归档包名）/ a recipe's version chain:
/// the source checkout's trace (prefetch-cache .srcver, then recipe-wd
/// .srcver — the path materialize's inline resolve writes) -> the pc
/// module version -> the spec's own string (pinned ref / archive
/// package name)
fn built_version(name: &str, check: &str) -> String {
    let e = sys::env();
    for p in [
        e.work.join("src-cache").join(name).join(".srcver"),
        work_dir().join(name).join(".srcver"),
    ] {
        let v = fsx::read(&p).trim().to_string();
        if !v.is_empty() {
            return v;
        }
    }
    let v = pc_version(check);
    if !v.is_empty() {
        return v;
    }
    crate::sources::spec_version(name)
}

/// extras_applies：配方是否适用于当前平台
/// Whether the recipe applies to this platform
pub fn applies(targets: &str) -> bool {
    let e = sys::env();
    targets.split(',').any(|tok| {
        let mut it = tok.trim().splitn(2, ':');
        let os = it.next().unwrap_or("");
        let arch = it.next();
        (os == "all" || os == e.os.name()) && (arch.is_none() || arch == Some(e.arch.name()))
    })
}

/// disable 联动判定：配方旗标里 --enable-X 的每一个 X 对本平台都
/// disable（未声明=默认关）时返回 Some（被关的特性名列表）——配方
/// 不必构建。flags "-"（基础设施）与无 --enable 牌的配方永不跳过；
/// 有一个特性仍 enable 就得建。intent 为 None（yaml 解析失败）时
/// 一律不跳——宁可白建不可漏建，yaml 的错误会在 configure 前爆开
/// skip-on-disable verdict: when EVERY --enable-X in the recipe's
/// flags resolves to disabled for this platform (undeclared counts as
/// the default disable), return Some(the disabled feature names) —
/// the recipe need not build. flags "-" (infrastructure) and recipes
/// without any --enable token never skip; one still-enabled feature
/// means build. With intent None (yaml failed to parse) nothing is
/// ever skipped — building needlessly beats building too little, and
/// the yaml error blows up before configure anyway
fn disabled_by_intent(r: &Recipe, intent: &Option<HashMap<String, bool>>) -> Option<Vec<String>> {
    let intent = intent.as_ref()?;
    let feats: Vec<&str> = r
        .flags
        .split_whitespace()
        .filter_map(|t| t.strip_prefix("--enable-"))
        .collect();
    if feats.is_empty() {
        return None;
    }
    // 不在 FEATURES 已知表的特性名（笔误）按不跳处理——cargo test 的
    // flags_known_features 校验在测试期就抓住这类漂移 / feature names
    // outside the FEATURES known-table (typos) never skip — the
    // flags_known_features cargo test catches that drift at test time
    let known: Vec<&str> = feats
        .iter()
        .copied()
        .filter(|f| crate::features::FEATURES.iter().any(|x| x.name == *f))
        .collect();
    if known.is_empty() {
        return None;
    }
    let off: Vec<String> = known
        .iter()
        .filter(|f| !intent.get(**f).copied().unwrap_or(false))
        .map(|f| f.to_string())
        .collect();
    if off.len() == known.len() {
        Some(off)
    } else {
        None
    }
}

/// extras_provided：平台自带栈已把库装进前缀（pc 模块必须来自平台栈
/// 自己的前缀、静态归档门槛也要过）/ the platform's own stack already
/// installed the library (pc modules must come from the platform stack's
/// own prefix and the static-archive gate must pass)
pub fn provided(check: &str) -> bool {
    let e = sys::env();
    for c in check.split(',') {
        let c = c.trim();
        if c == "-" || c.starts_with("file:") || c.starts_with("hdrsym:") || c.starts_with("arsym:")
        {
            if pkgcfg::check_token(c).is_err() {
                return false;
            }
            continue;
        }
        if !pkgcfg::exists(c) {
            return false;
        }
        // .pc 必须来自 $MSYSTEM_PREFIX（pacman 这类平台栈自己的树）且
        // 不属于 deps 前缀——系统 -dev 包不算"已提供"；deps 前缀里无
        // .ok 的 .pc 更不算：那是快照残留（配方建过或该建的），骑平台
        // 捷径会永久跳过重建。实证：fontconfig 配方上线时快照已带
        // 2.16 文件且无 .ok，provided 永远放行 → pango 卡 >=2.17。
        // linux/mac 上 env_prefix==prefix，此条件恒假——跳过权全部
        // 归还给 .ok 哈希校验 / the .pc must come from $MSYSTEM_PREFIX
        // (the platform stack's own tree, e.g. pacman) yet NOT the deps
        // prefix — a system -dev package is not "provided", and neither
        // is an .ok-less .pc inside the deps prefix: that is snapshot
        // residue from a recipe that built or should build it, and
        // riding the platform shortcut skips the rebuild forever.
        // Empirical: the fontconfig recipe went live while snapshots
        // already carried 2.16 files and no .ok — provided let it
        // through permanently and pango's >=2.17 check failed.
        // On linux/mac env_prefix==prefix so this is always false —
        // skip authority returns to the .ok hash check entirely
        let pcd = pkgcfg::variable(c, "pcfiledir");
        let from_platform = !e.env_prefix.is_empty()
            && pcd.starts_with(e.env_prefix.as_str())
            && (e.prefix.is_empty() || !pcd.starts_with(e.prefix.as_str()));
        if !from_platform {
            return false;
        }
    }
    pkgcfg::static_libs_ok(check).is_ok()
}

/// 配方 .ok 标记的期望哈希：配方分组源码 + 工具链指纹 + 同名源规格。
/// 源规格（git ref / archive sha256 / submodules）必须参与：钉版本一变，
/// 恢复出来的 .ok 就得失效，否则旧版本快照无限续命（实证：fontconfig
/// 已钉 2.17+，2.16 的 provided 仍放行，pango 卡 >=2.17 全平台挂）。
/// 同名键缺席按空处理（异名源配方如 ffnvcodec→nv-codec-headers）；
/// 多源配方只覆盖主源——次要源换版时一般也伴随配方改动。
/// Expected .ok hash: group source + toolchain fingerprint + same-named
/// source spec. The spec (git ref / archive sha256 / submodules) must
/// take part: a bumped version pin has to invalidate a restored .ok, or
/// the stale snapshot rides forever (empirical: fontconfig stayed
/// "provided" at 2.16 after the 2.17+ pin and pango's >=2.17 check
/// failed on every platform). A missing same-named key counts as empty
/// (renamed-source recipes like ffnvcodec -> nv-codec-headers);
/// multi-source recipes cover the primary source only — a secondary
/// source bump normally rides a recipe change anyway.
pub fn recipe_sum(r: &Recipe) -> Result<String, String> {
    let tc = crate::deps::toolchain();
    let spec = crate::sources::spec(r.name)
        .map(|s| format!("{s:?}"))
        .unwrap_or_default();
    // :pic 盐（仅 linux-x86_64）：x86_64 的 -fPIC 真实改变目标代码
    // （GOT 间接寻址），引入前的旧快照 .a 链不进 .so——混盐逼其重建
    // 一轮。aarch64 寻址天生位置无关（ADRP），旧 .a 本就可链 .so；
    // PE 无 PIC 概念——两者无需盐，快照平滑续用 / the :pic salt
    // (linux-x86_64 only): -fPIC genuinely changes x86_64 codegen
    // (GOT indirection), so pre-PIC snapshot .a files can't link into
    // .so — the salt forces one rebuild. aarch64 addressing is
    // position-independent by design (ADRP) and PE has no PIC concept
    // — both ride their existing snapshots without a salt
    let mode = if sys::env().os == sys::Os::Linux && sys::env().arch == sys::Arch::X86_64 {
        // :u24 盐：linux-x86_64 构建腿挪到 ubuntu-24.04 后工具链代数
        // 整个降档（gcc-16→14、glibc 2.43→2.39）——沿用 resolute 时代
        // 快照的 .a 会让 gcc-16 编出的 C++ 对象去找 noble 版
        // 历史快照里残留 -mavx2 污染的 zimg 对象（启动期 SIGILL）。
        // 必须整树重建一轮 / the :u24 salt: moving the linux-x86_64
        // leg to ubuntu-24.04 drops the whole toolchain generation
        // (gcc-16→14, glibc 2.43→2.39) — resolute-era snapshot .a
        // files would make gcc-16-built C++ objects chase GLIBCXX
        // symbols absent from noble's libstdc++.a; and the old
        // snapshot still carries -mavx2-poisoned zimg objects
        // (startup SIGILL). One full rebuild is mandatory
        ":pic:u24"
    } else {
        ""
    };
    sys::sha256_data(format!("{}{tc}{spec}{mode}", r.src).as_bytes())
}

/// extras_run：主循环 / main loop
pub fn run_all() -> Result<(), String> {
    let e = sys::env();
    let state = state_dir();
    let work = work_dir();
    fsx::install_d(&state)?;
    fsx::install_d(&work)?;
    fsx::write(&state.join("flags.txt"), "")?;
    fsx::write(&state.join("status.txt"), "")?;
    // "done" 只在整表走完后才触碰——半途死掉的 status.txt 绝不能被
    // --save-deps 误当成一次完成的 extras 扫描
    // "done" is only touched once the whole table has been visited — a
    // status.txt left by a mid-pass death must not be mistaken for a
    // finished extras pass by --save-deps
    let _ = std::fs::remove_file(state.join("done"));

    // 直调 autoreconf 的配方需要 aclocal 看到装进前缀的宏——在本进程环境
    // 导出一次，所有子进程继承 / recipes calling autoreconf directly need
    // aclocal to see prefix-installed macros — export once here so every
    // child inherits it
    let aclocal = std::env::var("ACLOCAL_PATH").unwrap_or_default();
    // SAFETY：引擎循环开始、尚无并发任务 / SAFETY: engine loop start, no
    // concurrent tasks yet
    unsafe {
        std::env::set_var(
            "ACLOCAL_PATH",
            if aclocal.is_empty() {
                format!("{}/share/aclocal", e.prefix)
            } else {
                format!("{}/share/aclocal:{aclocal}", e.prefix)
            },
        );
        // 配方内部 cargo 拉取（rav1e/librsvg 的 Rust 依赖）不经我们的
        // git 设施——cargo 自带网络旋钮喂满：10 次重试、1KB/s 停流判
        // 死、关 HTTP/2 多路复用（单流停滞不再拖死整批并发）。用户
        // 自设值不覆盖 / cargo fetches inside recipes (rav1e/librsvg
        // Rust deps) bypass our git plumbing — feed cargo's own
        // network knobs in full: 10 retries, stall-kill at 1KB/s,
        // HTTP/2 multiplexing off (one stalled stream no longer sinks
        // the whole batch). An operator-set value is never clobbered
        for (k, v) in [
            ("CARGO_NET_RETRY", "10"),
            ("CARGO_HTTP_MULTIPLEXING", "false"),
            ("CARGO_HTTP_LOW_SPEED_LIMIT", "1024"),
        ] {
            if std::env::var(k).is_err() {
                std::env::set_var(k, v);
            }
        }
        if e.os != sys::Os::Windows {
            // 前缀不在编译器默认搜索路径上——跨配方探测（nettle 找
            // -lgmp、libpng 找 zlib.h 这类不经 pkg-config 的原始检查）
            // 需要显式 -I/-L。Windows 的 msys env_prefix 已在编译器
            // 路径上，无需重复 / the prefix is not on the compiler's
            // default search path — cross-recipe probes that bypass
            // pkg-config (nettle's raw -lgmp check, libpng looking for
            // zlib.h) need explicit -I/-L. The msys env_prefix already
            // sits on the compiler path on Windows
            let inc = format!("-I{}/include", e.prefix);
            let lib = format!("-L{}/lib", e.prefix);
            for var in ["CPPFLAGS", "CFLAGS", "CXXFLAGS"] {
                let cur = std::env::var(var).unwrap_or_default();
                if !cur.contains(&inc) {
                    std::env::set_var(var, format!("{cur} {inc}").trim());
                }
            }
            let cur = std::env::var("LDFLAGS").unwrap_or_default();
            if !cur.contains(&lib) {
                std::env::set_var("LDFLAGS", format!("{cur} {lib}").trim());
            }
            // 依赖一律 PIC：x86_64 上 PIC 的寄存器代价≈0（aarch64 的
            // ADRP 寻址天生位置无关，-fPIC 是 no-op），换来的是同一份
            // deps 快照静态/共享两种产物通吃——.a 链进 .so 的合法性
            // 不依赖构建模式，共享构建才不用另起一条 deps 通道 /
            // unconditionally PIC: the register tax is ~zero on
            // x86_64 (aarch64's ADRP addressing is position-independent
            // by design, -fPIC a no-op there) — and in return one deps
            // snapshot serves both static and shared products: .a-into-
            // .so legality no longer depends on the build mode, so a
            // shared build needs no second deps channel
            for var in ["CFLAGS", "CXXFLAGS"] {
                let cur = std::env::var(var).unwrap_or_default();
                if !cur.contains("-fPIC") {
                    std::env::set_var(var, format!("{cur} -fPIC").trim());
                }
            }
        }
    }

    // 先修好重复的 .pc 键行——恢复的前缀可能带着重复 Libs.private 的
    // .pc，它会死在 extras_provided 的 pkg-config --exists 上
    // heal duplicated .pc keyword lines first — a restored prefix can carry
    // a repeated Libs.private that dies inside extras_provided's
    // `pkg-config --exists`
    pkgcfg::dedup_fields();

    // iconv 传染归一：快照里缺 -liconv 的 .pc 必须在任何配方探测前
    // 愈合——缓存提到循环外，让每配方验收后的复扫只吃新产归档
    // （libxml2/glib 等快照件的 -liconv 缺失实证：linux-arm64-legacy
    // 的 rsvg-convert 链接死）/ iconv contagion normalize: snapshot
    // .pc files missing -liconv must heal before any recipe probes
    // them — hoist the cache out of the loop so the per-recipe
    // re-scan only pays for newly produced archives (observed:
    // libxml2/glib snapshot .pc files missing -liconv killed
    // rsvg-convert's link on linux-arm64-legacy)
    let mut iconv_cache = Default::default();
    heal_iconv_contagion(&e.prefix_win, &mut iconv_cache);

    let status = state.join("status.txt");
    let flagsf = state.join("flags.txt");
    // (配方名, 失败原因)——原因要进末尾的失败明细与 step summary，
    // status.txt 仍只写 "name failed" 两词（下游按词尾判定）/ (name,
    // reason) — the reason feeds the closing failure detail and the step
    // summary; status.txt keeps the bare "name failed" pair (downstream
    // code matches the line suffix)
    let mut failed: Vec<(String, String)> = Vec::new();
    // 版本清单在内存里累积、整表走完后一次性落盘——逐配方读写文件是
    // O(n²) 无谓 IO / the version map accumulates in memory and lands on
    // disk once after the whole pass — per-recipe load+save would be
    // O(n²) pointless IO
    let mut versions = versions_map();
    // provided 名单：收尾刷新跳过它们——已装库的版本归平台栈，不能拿
    // 源码 spec 顶替 / the provided set: the closing refresh skips
    // them — an installed lib's version belongs to the platform stack,
    // the source spec must not stand in for it
    let mut provided_set: HashSet<String> = HashSet::new();

    let table = crate::recipes::table();
    // features 意图门：disable（含未声明）的特性不再构建对应配方——
    // 意图只在 features yaml 一处表达。yaml 解析失败时降级为 None
    // （不跳任何配方）——宁可白建，yaml 的错误会在 configure 前爆开
    // the features intent gate: features disabled here (undeclared
    // counts) skip their recipes — intent is written once in the
    // features yaml. A yaml parse failure degrades to None (nothing
    // skipped) — building needlessly beats building too little, and
    // the yaml error blows up before configure anyway
    let fintent = match crate::features::intent() {
        Ok(m) => Some(m.into_iter().collect::<HashMap<String, bool>>()),
        Err(e) => {
            log::warn(&format!(
                "features intent unavailable ({e}); skip-on-disable linkage off"
            ));
            None
        }
    };
    // 预取全部适用配方的源码——下载/CI 查询在后台并发，配方编译在
    // 前台串行；多源配方的附加源名一并登记（本平台清单里没有的键会被
    // 静默跳过）/ prefetch every applicable recipe's source — downloads
    // and CI queries run concurrently in the background while recipes
    // compile serially in the foreground; the extra source names of
    // multi-source recipes are registered too (keys absent from this
    // platform's map are skipped quietly)
    let names: Vec<String> = table
        .iter()
        .filter(|r| applies(r.targets) && disabled_by_intent(r, &fintent).is_none())
        .map(|r| r.name.to_string())
        .chain(
            [
                "vulkan-headers",
                "vulkan-shim",
                "opencl-headers",
                "opencl-icd",
                "spirv-cross",
                "lv2",
                "zix",
                "serd",
                "sord",
                "sratom",
                "lilv",
                // ffnvcodec 配方的源键与配方名不同 /
                // the ffnvcodec recipe's sources key differs from its name
                "nv-codec-headers",
            ]
            .iter()
            .map(|s| s.to_string()),
        )
        .collect();
    crate::sources::prefetch(names);
    // 本次适用配方名集——循环后给版本清单剪枝用（for 会搬走 table，
    // 这里先借出名字）/ this pass's applicable recipe names — the
    // post-loop version-map prune needs them (the for loop moves
    // table, so borrow the names here first)
    let applicable: HashSet<String> = table
        .iter()
        .filter(|r| applies(r.targets) && disabled_by_intent(r, &fintent).is_none())
        .map(|r| r.name.to_string())
        .collect();

    for r in table {
        if !applies(r.targets) {
            continue;
        }
        // disable 联动：特性对本平台关闭的配方不构建、不记旗标——
        // status 落 "skipped" 行供审计 / skip-on-disable linkage: a
        // recipe whose feature is off here is neither built nor
        // flag-recorded — a "skipped" status line stays for audit
        if let Some(off) = disabled_by_intent(&r, &fintent) {
            fsx::append_line(&status, &format!("{} skipped", r.name))?;
            log::log(&format!(
                "[extras] {}: skipped (feature {} disabled for this platform)",
                r.name,
                off.join(", ")
            ));
            continue;
        }
        let okf = state.join(format!("{}.ok", r.name));
        let rsum = recipe_sum(&r)?;

        // 已在平台自带栈里进了前缀：只记旗标，不再构建；但有 .ok 标记且
        // 配方已改（rsum 不同）时不能骑 provided 捷径继续用过期归档
        // already in the prefix from the platform's own stack: record flags
        // only; but a stale .ok with a changed recipe must not ride the
        // provided shortcut
        if provided(r.check) && (!okf.is_file() || fsx::read(&okf).trim() == rsum) {
            if r.flags != "-" {
                fsx::append_line(&flagsf, r.flags)?;
            }
            fsx::append_line(&status, &format!("{} provided", r.name))?;
            // 平台栈自带的库：版本问它自己的 .pc / platform-provided:
            // ask its own .pc for the version
            versions.insert(r.name.to_string(), non_empty(pc_version(r.check)));
            provided_set.insert(r.name.to_string());
            log::log(&format!("[extras] {}: provided by platform", r.name));
            continue;
        }
        if okf.is_file()
            && fsx::read(&okf).trim() == rsum
            && pkgcfg::check_spec(r.check).is_ok()
            && pkgcfg::static_libs_ok(r.check).is_ok()
        {
            if r.flags != "-" {
                fsx::append_line(&flagsf, r.flags)?;
            }
            fsx::append_line(&status, &format!("{} cached", r.name))?;
            // 快照恢复的库不重建，但版本链与新构建同款：.srcver → pc
            // → spec——check 用 file:/arsym: 牌的配方 pc 查不到，
            // .srcver/spec 仍能给真版本 / a snapshot-restored lib is
            // not rebuilt, but its version chain matches a fresh build:
            // .srcver -> pc -> spec — recipes whose check uses
            // file:/arsym: tokens have no pc to ask, .srcver/spec still
            // answers
            let v = built_version(r.name, r.check);
            if !v.is_empty() {
                versions.insert(r.name.to_string(), v);
            } else {
                versions
                    .entry(r.name.to_string())
                    .or_insert_with(|| "-".into());
            }
            log::log(&format!("[extras] {}: cached", r.name));
            continue;
        }

        log::group_begin(&format!("extras: {}", r.name));
        let wd = work.join(r.name);
        fsx::rm_rf(&wd);
        fsx::install_d(&wd)?;
        let ctx = Ctx {
            wd: wd.clone(),
            name: r.name,
        };

        // 配方体是进程内 Rust 函数，但为了给每配方落一份完整日志，用
        // `recipe-run` 子命令把它作为子进程重入：输出仍直通本进程日志
        // （CI 折叠组提供隔离），run_tee 同步写 <work>/extras/<name>.log
        // ——失败时日志包里就有完整现场，而不是只剩 status.txt 一行
        // "failed"
        // the recipe body is an in-process Rust fn, but to land a complete
        // per-recipe log it is re-entered as a subprocess via the
        // `recipe-run` subcommand: output still streams to our log (CI fold
        // groups isolate it) while run_tee mirrors it into
        // <work>/extras/<name>.log — a failure leaves the whole scene in the
        // log bundle instead of a lone "failed" line in status.txt
        // 预取句柄在父进程——派生前先等本配方的源码落地 done 标记，
        // 让子进程的 materialize 走磁盘缓存命中而不是重复下载
        // the prefetch handle lives in the parent — await this recipe's
        // done marker before spawning so the child's materialize hits
        // the on-disk cache instead of downloading twice
        crate::sources::wait_prefetch(r.name);
        let rlog = work.join(format!("{}.log", r.name));
        let rc = match std::env::current_exe() {
            Ok(exe) => {
                match sys::run_tee(&exe.to_string_lossy(), &["recipe-run", r.name], &wd, &rlog) {
                    Ok(code) => Ok(code),
                    Err(spawn_err) => {
                        // 派生失败退回进程内执行——日志少了但配方不丢 / spawn
                        // failure falls back to the in-process call — the log
                        // is lost but the recipe still runs
                        log::warn(&format!(
                            "recipe-run spawn failed ({spawn_err}); running in-process"
                        ));
                        (r.run)(&ctx).map(|_| 0)
                    }
                }
            }
            Err(spawn_err) => {
                log::warn(&format!(
                    "current_exe failed ({spawn_err}); running in-process"
                ));
                (r.run)(&ctx).map(|_| 0)
            }
        };

        // 验收错误先拎出来——它才是"为什么算失败"的答案，后面得补进
        // .log / lift the acceptance error out first — it is the answer
        // to "why did this count as failed" and must reach the .log
        let check_err = if rc == Ok(0) {
            pkgcfg::check_spec(r.check)
                .err()
                .or_else(|| pkgcfg::static_libs_ok(r.check).err())
        } else {
            None
        };

        if rc == Ok(0) && check_err.is_none() {
            fsx::write(&okf, &format!("{rsum}\n"))?;
            if r.flags != "-" {
                fsx::append_line(&flagsf, r.flags)?;
            }
            fsx::append_line(&status, &format!("{} ok", r.name))?;
            // 新构建：版本痕迹 > pc 版本 / freshly built: the source
            // version trace beats the pc version
            versions.insert(
                r.name.to_string(),
                non_empty(built_version(r.name, r.check)),
            );
            // 本配方新产的 .pc/归档赶在下游配方探测前归一：键行愈合
            // （-l+绝对路径畸形、重复键行——SDL 的 listtostr 病就是
            // 实证）+ iconv 传染——缓存热，未重建的归档零成本 /
            // normalize this recipe's fresh .pc/archives before
            // downstream recipes probe: key-line healing (-l+abspath
            // malformation, duplicate key lines — SDL's listtostr
            // disease is empirical) + iconv contagion — warm cache
            // makes untouched archives free
            pkgcfg::dedup_fields();
            heal_iconv_contagion(&e.prefix_win, &mut iconv_cache);
            log::log(&format!("[extras] {}: ok", r.name));
        } else {
            let reason = match &rc {
                Err(e) => format!("recipe error: {e}"),
                Ok(0) => format!(
                    "post-build acceptance check failed: {}",
                    check_err.as_deref().unwrap_or("unknown")
                ),
                // 非零退出本身不说明任何事——把 .log 的错误尾行带进原因，
                // CI 上点开折叠组之前就能看见具体错 / a bare exit code
                // explains nothing — carry the log's error tail in the
                // reason so the concrete failure is visible without
                // opening the fold group
                Ok(code) => {
                    let tail = error_tail(&rlog, 6);
                    if tail.is_empty() {
                        format!("recipe error: recipe-run exited {code}")
                    } else {
                        format!("recipe-run exited {code}: {tail}")
                    }
                }
            };
            println!("{reason}");
            // CI 下 run_tee 不回显子进程输出——单行摘要之外再把失败配方
            // 日志的 verbatim 尾部打出来，控制台里看得见现场；全量仍在
            // <name>.log / run_tee does not echo child output under CI —
            // beyond the one-line digest print the failed recipe's
            // verbatim log tail so the console shows the scene; the full
            // log still lives in <name>.log
            println!("{}", sys::log_tail(&rlog, 40));
            // 验收失败时 .log 里只有一段干净的构建输出——把失败结论也补进
            // 去，否则日志包看得见成功、看不见为什么算失败 / on an
            // acceptance failure the .log holds only a clean build —
            // append the verdict so the bundle shows why it counts as
            // failed
            let _ = fsx::append_line(&rlog, &format!("recipe-run {}: {reason}", r.name));
            fsx::append_line(&status, &format!("{} failed", r.name))?;
            log::warn(&format!(
                "optional library '{}' failed to build and is left out of this build",
                r.name
            ));
            failed.push((r.name.to_string(), reason.clone()));
            // 失败的库不进二进制——旧版本行一并摘除 / a failed lib is
            // not in the binary — its stale version row goes too
            versions.remove(r.name);
            // 失败现场在 wd 删除前抢救：<name>.log 只是输出流，
            // config.log 这类文件才是"检查为何没过"的答案
            // salvage the scene before wd is deleted: <name>.log is the
            // output stream; files like config.log answer why the checks
            // failed
            salvage_failure(&wd, r.name);
        }
        log::group_end();
        fsx::rm_rf(&wd);
    }

    // 版本清单收尾：先把剩余预取全部 join——cached/provided 分支从不
    // 等本配方的预取，其 .srcver 可能还在落盘途中；join 后统一刷新
    // "-"/缺失行（provided 跳过——已装库的版本归平台栈，源码 spec
    // 不能顶替）。然后剪枝落盘：只留本次适用配方的行——配方从表里
    // 移除后旧行不随快照续命 / version-map wrap-up: join every
    // outstanding prefetch first — the cached/provided branches never
    // await their recipe's prefetch so its .srcver may still be
    // landing; then refresh every "-"/missing row (provided skipped —
    // an installed lib's version belongs to the platform stack, the
    // source spec must not stand in). Finally prune+persist: keep only
    // rows of recipes applicable this pass — a recipe removed from the
    // table must not ride the snapshot forever
    for r in crate::recipes::table()
        .iter()
        .filter(|r| applies(r.targets) && disabled_by_intent(r, &fintent).is_none())
    {
        crate::sources::wait_prefetch(r.name);
        if provided_set.contains(r.name) {
            continue;
        }
        if matches!(versions.get(r.name).map(String::as_str), None | Some("-")) {
            let v = built_version(r.name, r.check);
            if !v.is_empty() {
                versions.insert(r.name.to_string(), v);
            }
        }
    }
    versions.retain(|n, _| applicable.contains(n));
    save_versions(&versions);

    // postfix（.pc 元数据修补+归档去重）与配方同权：group + run_tee 落
    // extras/postfix.log——它动的是全配方共享的 .pc/归档，出问题光看单
    // 配方日志根本定位不到 / postfix (.pc-metadata patch + archive dedup)
    // gets recipe-grade treatment: its own group + run_tee into
    // extras/postfix.log — it mutates .pc files/archives shared by every
    // recipe, and a breakage is undiagnosable from any single recipe log
    log::group_begin("extras: postfix (patch pkg-config metadata)");
    let plog = work.join("postfix.log");
    let prc = match std::env::current_exe() {
        Ok(exe) => match sys::run_tee(&exe.to_string_lossy(), &["postfix-run"], &work, &plog) {
            Ok(code) => Ok(code),
            Err(spawn_err) => {
                log::warn(&format!(
                    "postfix-run spawn failed ({spawn_err}); running in-process"
                ));
                postfix().map(|_| 0)
            }
        },
        Err(spawn_err) => {
            log::warn(&format!(
                "current_exe failed ({spawn_err}); running in-process"
            ));
            postfix().map(|_| 0)
        }
    };
    log::group_end();

    if prc != Ok(0) {
        // Ok(非零) 是子进程失败；Err 是进程内调用失败——两种口径归一成
        // 一句原因 / Ok(nonzero) = subprocess failure; Err = in-process
        // call failure — fold both into one reason
        let why = match &prc {
            Err(e) => e.clone(),
            Ok(code) => {
                let tail = error_tail(&plog, 6);
                if tail.is_empty() {
                    format!("postfix-run exited {code}")
                } else {
                    format!("postfix-run exited {code}: {tail}")
                }
            }
        };
        println!("archive post-processing failed: {why}");
        // 同上的 verbatim 尾部 / same verbatim tail as the recipe path
        println!("{}", sys::log_tail(&plog, 40));
        fsx::append_line(&status, "postfix failed")?;
        let _ = fsx::append_line(&plog, &format!("postfix-run: {why}"));
        let _ = std::fs::copy(&status, work.join("extras-status.txt"));
        let _ = std::fs::copy(&flagsf, work.join("extras-flags.txt"));
        step_summary_failures(e, &[("archive post-processing".to_string(), why.clone())]);
        return Err(format!(
            "archive post-processing failed, refusing to configure FFmpeg: {why}"
        ));
    }

    log::log("[extras] summary:");
    print!("{}", fsx::read(&status));
    let _ = std::fs::copy(&status, work.join("extras-status.txt"));
    let _ = std::fs::copy(&flagsf, work.join("extras-flags.txt"));

    // 失败的配方让它的库进不了最终二进制。上面的失败被收集而不中断，
    // 一次 run 能显示全部；这道门槛在 FFmpeg 还没配置时把它们变成致命
    // a failed recipe leaves its library out of the final binary. Failures
    // were collected without stopping so one run shows all of them; this
    // gate turns them fatal before FFmpeg is even configured
    if !failed.is_empty() {
        // 明细再打一次——summary 段是折叠组外最容易被看到的地方；同时写
        // $GITHUB_STEP_SUMMARY，run 首页直接给出具体错因 / print the
        // reasons once more under the summary — the spot most likely to
        // be seen outside fold groups — and into $GITHUB_STEP_SUMMARY so
        // the run page shows the concrete cause
        log::log("[extras] failure details:");
        for (n, why) in &failed {
            log::log(&format!("  {n}: {why}"));
        }
        step_summary_failures(e, &failed);
        return Err(format!(
            "required libraries failed to build, refusing to continue: {}",
            failed
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }

    // 全绿才算跑完——done 是 save-deps 的"完成快照"判定。此前它在失败
    // 检查之前无条件落盘，脏前缀被打上"完成"时间戳快照发出去 / only an
    // all-green pass earns done — save-deps reads it as the complete-
    // snapshot signal. It used to be written unconditionally before the
    // failure check, so dirty prefixes shipped as timestamped "complete"
    // snapshots
    fsx::write(&state.join("done"), "")?;
    Ok(())
}

/// 把失败明细追加到 $GITHUB_STEP_SUMMARY（CI run 首页）；本地运行/未设
/// 时静默跳过。reason 可能含 `|`，用列表不用表格 / Append the failure
/// detail to $GITHUB_STEP_SUMMARY (the CI run's front page); quietly skip
/// when unset (local runs). Reasons may contain `|` — a bullet list, not
/// a table
fn step_summary_failures(e: &sys::Env, failed: &[(String, String)]) {
    let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let mut md = format!(
        "## deps extras — {} — failed recipes / 失败配方\n\n",
        e.plat_pkg()
    );
    for (n, why) in failed {
        md.push_str(&format!("- **{n}** — {why}\n"));
    }
    md.push_str("\n详见日志工件中的 `<name>.log` / see `<name>.log` in the logs artifact\n");
    let _ = fsx::append_line(Path::new(&path), &md);
}

/// 从 <name>.log 抽"像错误"的尾行：非零退出的配方在日志里只留下整段
/// 构建输出，光报 "exited 1" 没人知道为什么。取最后几行匹配错误样式
/// 的内容（编译/链接/配置器的标准措辞），都没有就退化为末尾非空行。
/// Extract the error-looking tail lines from <name>.log: a recipe that
/// exited nonzero leaves a wall of build output, and a bare "exited 1"
/// says nothing. Take the last lines matching stock error phrasing from
/// compilers/linkers/configurers; fall back to the last non-empty lines.
fn error_tail(log: &Path, max_lines: usize) -> String {
    const PATTERNS: &[&str] = &[
        "error",
        "failed",
        "undefined",
        "not found",
        "no such",
        "cannot",
        "fatal",
        "missing",
        "ld returned",
        "ninja: build stopped",
    ];
    let text = fsx::read(log);
    let lines: Vec<&str> = text.lines().collect();
    // 小写化匹配——Error/ERROR/error 一族措辞全收 / case-folded matching
    // — catches the Error/ERROR/error family uniformly
    let mut hits: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| {
            let t = l.trim();
            if t.is_empty() {
                return false;
            }
            let low = t.to_lowercase();
            PATTERNS.iter().any(|p| low.contains(p))
        })
        .collect();
    if hits.is_empty() {
        hits = lines
            .iter()
            .copied()
            .filter(|l| !l.trim().is_empty())
            .collect();
    }
    let tail: Vec<&str> = hits
        .iter()
        .rev()
        .take(max_lines)
        .copied()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    // 单行汇总、限长——要进 status 行外的失败明细与 step summary，不能
    // 变成又一面日志墙 / one-line digest, length-capped — this feeds the
    // failure detail and the step summary, it must not become another
    // log wall
    let joined = tail
        .iter()
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join(" | ");
    let mut s: String = joined.chars().take(400).collect();
    if joined.chars().count() > 400 {
        s.push('…');
    }
    s
}

/// `recipe-run` 子命令（内部）：按名执行单个配方。run_all 把每个配方
/// 作为子进程重入——输出经 run_tee 直通父进程日志并同步落
/// <name>.log；子进程 exit code 即配方成败。
/// The internal `recipe-run` subcommand: run one recipe by name. run_all
/// re-enters every recipe through it as a subprocess so run_tee can pass
/// the output through to the parent's log while landing it in
/// <name>.log; the child exit code is the recipe's verdict.
pub fn run_recipe(name: &str) -> Result<(), String> {
    let table = crate::recipes::table();
    // 同名多平台配方必须带平台过滤——glib(mac/windows) 与
    // libplacebo(windows/linux+mac) 这类同名条目共享一个名字，裸名查找
    // 永远命中排序后的第一个，子进程于是在 linux 上跑 windows 配方体
    // （实证：beta 首轮三腿的 libplacebo 全部执行 -Dshaderc=enabled
    // -Dd3d11=enabled 的 windows 配方，spirv_cross 头装进了 linux 前
    // 缀）。父循环本就只调起适用配方，子进程查找镜像同一条件 / same-name
    // multi-platform recipes demand the platform filter — entries like
    // glib (mac/windows) and libplacebo (windows/linux+mac) share one
    // name, so a bare-name lookup always hits the first in sort order and
    // the subprocess runs the windows body on linux (empirical: all three
    // beta-round-one legs executed libplacebo's windows recipe —
    // -Dshaderc=enabled -Dd3d11=enabled — installing spirv_cross headers
    // into the linux prefix). The parent loop only ever invokes
    // applicable recipes; the child lookup mirrors the same condition
    let r = table
        .iter()
        .find(|r| r.name == name && applies(r.targets))
        .ok_or_else(|| format!("unknown recipe '{name}'"))?;
    let wd = work_dir().join(r.name);
    fsx::install_d(&wd)?;
    let ctx = Ctx { wd, name: r.name };
    (r.run)(&ctx)
}

/// `postfix-run` 子命令入口：与 recipe-run 同款子进程重入，让 run_tee
/// 能把整个修补过程逐字落进 extras/postfix.log / entry point of the
/// `postfix-run` subcommand: same subprocess re-entry as recipe-run so
/// run_tee can land the whole fixup verbatim in extras/postfix.log
pub fn run_postfix() -> Result<(), String> {
    postfix()
}

/// 配方失败后、工作目录被删前，把构建系统留下的诊断日志（config.log /
/// meson-log.txt / CMake 的 Error/Output/ConfigureLog 等）抢救到
/// <work>/failed/<name>/——<name>.log 是输出流，这些文件才是"检查为
/// 何没过"的现场。
/// After a recipe fails — before its work dir is deleted — salvage the
/// diagnostic logs the build systems left behind (config.log /
/// meson-log.txt / CMake's Error/Output/ConfigureLog etc.) into
/// <work>/failed/<name>/: <name>.log is the output stream; these files
/// are the scene of why the checks failed.
fn salvage_failure(wd: &Path, name: &str) {
    let dst = sys::env().work.join("failed").join(name);
    for f in fsx::walk(wd) {
        let n = f
            .file_name()
            .map(|x| x.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let keep = n.ends_with(".log") || n == "meson-log.txt" || n == "cmakeconfigchangelog.yaml";
        if !keep {
            continue;
        }
        let Ok(rel) = f.strip_prefix(wd) else {
            continue;
        };
        let _ = fsx::install(&f, &dst.join(rel));
    }
}

/// extras_vendored_manifest <前缀相对路径> <stamp>：把 <stamp> 之后写进
/// 前缀的文件清单落成 vendored 清单（仅 windows——前缀与 pacman 共树）
/// Record every file written into the prefix after <stamp> as a vendored
/// manifest (windows only — the prefix shares a tree with pacman there)
pub fn vendored_manifest(rel: &str, stamp: SystemTime) -> Result<(), String> {
    let e = sys::env();
    if e.os != sys::Os::Windows {
        return Ok(());
    }
    let root = sys::posix_to_win(&e.env_prefix, &e.msys2_root);
    let list = fsx::find_newer(&root, stamp);
    fsx::write(&root.join(rel), &format!("{}\n", list.join("\n")))
}

/// 等长记号在归档成员里做字节级改名
/// Equal-length byte rename inside every archive member that carries the
/// token
///
/// 实现：自解析归档头按偏移逐成员定位、原地改写。CLI `ar` 只能按名
/// 寻址——rust 归档里 `.rcgu.o` 重名成员成堆，`ar p` 永远只拿第一
/// 份，其余重名成员的引用留在旧名（实证：librav1e 改名后
/// `__RNv…___rust_alloc` undefined——定义所在成员被改、重名成员的
/// 引用没动）/ implementation: parse the archive header ourselves and
/// patch members in place by offset. The `ar` CLI addresses members by
/// name only — rust archives pile up duplicate `.rcgu.o` names where
/// `ar p` always yields the first copy, leaving the other same-named
/// members' references on the old name (empirical: after the librav1e
/// rename `__RNv…___rust_alloc` went undefined — the defining member
/// was renamed while duplicate-named members' references were not)
pub(crate) fn byte_rename(
    lib: &Path,
    pairs: &[(&str, &str)],
    _dir: &Path,
) -> Result<usize, String> {
    let map: HashMap<&[u8], &[u8]> = pairs
        .iter()
        .map(|(f, t)| (f.as_bytes(), t.as_bytes()))
        .collect();
    let mut buf = std::fs::read(lib).map_err(|e| format!("read {lib:?}: {e}"))?;
    if buf.len() < 8 || &buf[..8] != b"!<arch>\n" {
        return Err(format!("{lib:?}: not a standard ar archive"));
    }
    // NUL 分词：符号名在 strtab 里以 \x00 分隔——切成 token 流逐词查表
    // 单趟 O(n)，且精确命中边界不会误伤子串；顺带自动跳过 `//` 长名表
    // (\n 分隔无 \x00 token) 与成员头(≤16B 名段装不下 mangled 名)
    // / NUL-tokenize: symbol names are \x00-delimited inside string
    // tables — split into tokens and map each in one O(n) pass with
    // exact-boundary hits that cannot bruise substrings; automatically
    // skips the `//` long-name table (\n-delimited, no \x00 tokens) and
    // member headers (the ≤16B name field can't hold mangled names)
    fn patch_tokens(data: &mut [u8], map: &HashMap<&[u8], &[u8]>) -> bool {
        let mut hit = false;
        let mut i = 0;
        while i < data.len() {
            if data[i] == 0 {
                i += 1;
                continue;
            }
            let start = i;
            while i < data.len() && data[i] != 0 {
                i += 1;
            }
            if let Some(&t) = map.get(&data[start..i]) {
                data[start..i].copy_from_slice(t);
                hit = true;
                continue;
            }
            // LLVM 字符串表后缀合并：符号名可以是更长字符串的尾巴——
            // 定义成员的 .strtab 存 `.text._RNv…alloc\0` 一整串，st_name
            // 指向 `.` 之后（实证：rust 静态库定义 st_name 前字节是 0x2e，
            // 引用成员是 0x00）。只认 NUL 边界的整词匹配会漏掉定义名——
            // 引用改成 zRNv…、定义仍 _RNv…，librav1e 链测 zRNv…___rust_
            // alloc/panic 全家 undefined（arm64-legacy CI 实证，本地
            // ELF 复现一致）。逐 '.' 位置探后缀，命中则就地补尾——等长
            // 替换让 `.text._RNv…` 变 `.text.zRNv…`：节名无害，符号名
            // 后缀正确读出新名 / LLVM strtab suffix merging: a symbol
            // name can be the TAIL of a longer string — the defining
            // member's .strtab stores one `.text._RNv…alloc\0` blob with
            // st_name pointing past the `.` (empirical: def st_name is
            // preceded by 0x2e, refs by 0x00). Whole-token matching
            // alone misses definitions — refs go zRNv… while defs stay
            // _RNv… and the -lrav1e link test dies on the zRNv…___rust_
            // alloc/panic family (arm64-legacy CI, reproduced locally
            // on real ELF). Probe every post-'.' suffix and patch the
            // tail in place — equal-length rewrite turns
            // `.text._RNv…` into `.text.zRNv…`: a harmless section
            // name whose symbol-name suffix now resolves to the new name
            for k in start..i {
                if data[k] == b'.'
                    && k + 1 < i
                    && let Some(&t) = map.get(&data[k + 1..i])
                {
                    data[k + 1..i].copy_from_slice(t);
                    hit = true;
                    break;
                }
            }
        }
        hit
    }
    // 成员头数字段是右对齐空格填充的 ASCII 十进制 /
    // header numeric fields are space-padded ASCII decimals
    fn ascii_dec(b: &[u8]) -> usize {
        b.iter()
            .filter(|c| c.is_ascii_digit())
            .fold(0usize, |a, c| a * 10 + (c - b'0') as usize)
    }
    let mut renamed = 0usize;
    let mut pos = 8usize;
    while pos + 60 <= buf.len() {
        let hdr = &buf[pos..pos + 60];
        if &hdr[58..60] != b"`\n" {
            break;
        }
        let size = ascii_dec(&hdr[48..58]);
        let raw = &hdr[0..16];
        let mut dstart = pos + 60;
        // BSD `#1/N`：成员名前 N 字节内联在数据区开头 /
        // BSD `#1/N`: the member's first N bytes inline the name
        let inline = raw.strip_prefix(b"#1/").map(ascii_dec).unwrap_or(0);
        let name: &[u8] = if inline > 0 {
            buf.get(dstart..dstart + inline).unwrap_or(b"")
        } else {
            raw
        };
        // 索引/长名表成员跳过：GNU `/`、`//`、`/SYM64/`，BSD `__.SYMDEF*`
        // （含 #1/N 内联与直填两种名式）。`/NNN` 扩展名引用是普通成
        // 员，照常补丁 / skip index & long-name members: GNU `/`, `//`,
        // `/SYM64/`, BSD `__.SYMDEF*` (both #1/N-inline and direct-field
        // name forms). A `/NNN` extended-name reference is a normal
        // member — patch its data as usual
        let special = {
            let nz = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            let mut end = nz;
            while end > 0 && name[end - 1] == b' ' {
                end -= 1;
            }
            let t = &name[..end];
            t == b"/"
                || t == b"//"
                || t == b"/SYM64/"
                || t == b"/SYM64"
                || t.starts_with(b"__.SYMDEF")
        };
        if inline > 0 {
            dstart += inline;
        }
        let dlen = size.saturating_sub(inline);
        if !special
            && dstart + dlen <= buf.len()
            && patch_tokens(&mut buf[dstart..dstart + dlen], &map)
        {
            renamed += 1;
        }
        pos += 60 + size + (size & 1);
    }
    std::fs::write(lib, &buf).map_err(|e| format!("write {lib:?}: {e}"))?;
    Ok(renamed)
}

/// 把"册内全局 UNDEF ∩ 局部定义"的 Mach-O 符号就地提升为外部符号
/// （`n_type |= N_EXT`），返回改动的 nlist 条目数 /
/// promote archive members' symbols that are "global UNDEF ∩ local def"
/// to external (`n_type |= N_EXT`) in place; returns patched nlist count
///
/// 起因：新版 rustc 把 `__rustc` 分配/panic shim 以局部符号（N_SECT
/// 无 N_EXT）发进静态库成员——同 crate-hash 的 librsvg 同类 shim 仍
/// 是全局（0x0f），两版 rustc 的 codegen 差异。局部定义够不着其它
/// 成员的外部 UNDEF，裸 `-lrav1e` 链测 `__rust_alloc`/`realloc`/
/// `start_panic`/`alloc_zeroed`/`panic_cleanup` 全家 undefined——
/// 与 dedup 无关，归档天生不自洽。提升判据"本册某成员对外引它 ∧
/// 本册某成员局部定义它"恰好命中 mis-localized 导出 /
/// cause: newer rustc emits the `__rustc` alloc/panic shim as LOCAL
/// symbols (N_SECT without N_EXT) inside staticlib members — the
/// same-crate-hash librsvg shim is still global (0x0f), a codegen
/// difference across rustc versions. A local definition can't satisfy
/// the other members' external UNDEFs, so the bare `-lrav1e` test dies
/// on the whole `__rust_alloc/realloc/start_panic/alloc_zeroed/
/// panic_cleanup` family — inherent self-inconsistency, unrelated to
/// dedup. The criterion "undef'd globally in ≥1 member ∧ defined
/// locally in ≥1 member" hits exactly the mis-localized exports
fn macho_export_shim_defs(lib: &Path) -> Result<usize, String> {
    let mut buf = std::fs::read(lib).map_err(|e| format!("read {lib:?}: {e}"))?;
    if buf.len() < 8 || &buf[..8] != b"!<arch>\n" {
        return Err(format!("{lib:?}: not a standard ar archive"));
    }
    fn ascii_dec(b: &[u8]) -> usize {
        b.iter()
            .filter(|c| c.is_ascii_digit())
            .fold(0usize, |a, c| a * 10 + (c - b'0') as usize)
    }
    let mut undefs: HashSet<Vec<u8>> = HashSet::new();
    let mut locals: Vec<(Vec<u8>, usize)> = Vec::new(); // (名, n_type 字节位置) / (name, file offset of n_type byte)
    let mut pos = 8usize;
    while pos + 60 <= buf.len() {
        let hdr = &buf[pos..pos + 60];
        if &hdr[58..60] != b"`\n" {
            break;
        }
        let size = ascii_dec(&hdr[48..58]);
        let inline = hdr[0..16].strip_prefix(b"#1/").map(ascii_dec).unwrap_or(0);
        let dstart = pos + 60 + inline;
        let dlen = size.saturating_sub(inline);
        pos += 60 + size + (size & 1);
        let Some(data) = buf.get(dstart..dstart + dlen) else {
            continue;
        };
        // 只认 64 位小端 Mach-O；`.SYMDEF`/位码/文本成员自然出局 /
        // 64-bit LE Mach-O only — SYMDEF/bitcode/text members bow out
        if data.len() < 32 || data[..4] != [0xcf, 0xfa, 0xed, 0xfe] {
            continue;
        }
        let ncmds = u32::from_le_bytes(data[16..20].try_into().unwrap()) as usize;
        let mut lc = 32usize;
        let (mut symoff, mut nsyms, mut stroff, mut strsize) = (0usize, 0usize, 0usize, 0usize);
        for _ in 0..ncmds {
            if lc + 8 > data.len() {
                break;
            }
            let cmd = u32::from_le_bytes(data[lc..lc + 4].try_into().unwrap());
            let csz = u32::from_le_bytes(data[lc + 4..lc + 8].try_into().unwrap()) as usize;
            if cmd == 0x2 && lc + 24 <= data.len() {
                // LC_SYMTAB / LC_SYMTAB
                symoff = u32::from_le_bytes(data[lc + 8..lc + 12].try_into().unwrap()) as usize;
                nsyms = u32::from_le_bytes(data[lc + 12..lc + 16].try_into().unwrap()) as usize;
                stroff = u32::from_le_bytes(data[lc + 16..lc + 20].try_into().unwrap()) as usize;
                strsize = u32::from_le_bytes(data[lc + 20..lc + 24].try_into().unwrap()) as usize;
            }
            lc = lc.saturating_add(csz.max(8));
        }
        if nsyms == 0 || symoff + nsyms * 16 > data.len() || stroff + strsize > data.len() {
            continue;
        }
        for i in 0..nsyms {
            let n = symoff + i * 16;
            let strx = u32::from_le_bytes(data[n..n + 4].try_into().unwrap()) as usize;
            let ntype = data[n + 4];
            if strx == 0 || strx >= strsize {
                continue;
            }
            let s = stroff + strx;
            let e = match data[s..stroff + strsize].iter().position(|c| *c == 0) {
                Some(k) => s + k,
                None => continue,
            };
            let name = data[s..e].to_vec();
            let ty = ntype & 0x0e;
            if ntype & 0xe0 != 0 || ntype & 0x10 != 0 {
                continue; // N_STAB / N_PEXT 不参与 / skip stab & private-extern
            }
            if ty == 0 && ntype & 0x01 != 0 {
                undefs.insert(name);
            } else if (ty == 0x0e || ty == 0x02) && ntype & 0x01 == 0 {
                locals.push((name, dstart + n + 4));
            }
        }
    }
    let mut flipped = 0usize;
    for (name, at) in locals {
        if undefs.contains(&name) {
            buf[at] |= 0x01; // 打 N_EXT / set N_EXT
            flipped += 1;
        }
    }
    if flipped > 0 {
        std::fs::write(lib, &buf).map_err(|e| format!("write {lib:?}: {e}"))?;
    }
    Ok(flipped)
}

/// 枚举 ar 归档全部成员 Mach-O 符号表里的外部定义名（N_EXT 置位 ∧
/// N_TYPE≠N_UNDF）。自解析替代 `nm -g`——实证 mac nm 在 4000+ 成员的
/// librsvg-2.a 上漏报：真实共享外部定义 933 个它只吐了 376，dedup 的
/// shared 集被腰斩，ffmpeg 终链 894 个 duplicate / enumerate external
/// definition names (N_EXT set ∧ N_TYPE≠N_UNDF) across every member's
/// Mach-O symtab in an ar archive. Self-parsing replaces `nm -g` —
/// empirically mac nm under-reports on the 4000+-member librsvg-2.a:
/// the true shared external-def set is 933 while it emitted only 376,
/// which halved dedup's `shared` set and left 894 duplicates at the
/// final ffmpeg link
fn macho_def_names(lib: &Path) -> HashSet<String> {
    let Ok(buf) = std::fs::read(lib) else {
        return HashSet::new();
    };
    if buf.len() < 8 || &buf[..8] != b"!<arch>\n" {
        return HashSet::new();
    }
    fn ascii_dec(b: &[u8]) -> usize {
        b.iter()
            .filter(|c| c.is_ascii_digit())
            .fold(0usize, |a, c| a * 10 + (c - b'0') as usize)
    }
    let mut out = HashSet::new();
    let mut pos = 8usize;
    while pos + 60 <= buf.len() {
        let hdr = &buf[pos..pos + 60];
        if &hdr[58..60] != b"`\n" {
            break;
        }
        let size = ascii_dec(&hdr[48..58]);
        let inline = hdr[0..16].strip_prefix(b"#1/").map(ascii_dec).unwrap_or(0);
        let dstart = pos + 60 + inline;
        let dlen = size.saturating_sub(inline);
        pos += 60 + size + (size & 1);
        let Some(data) = buf.get(dstart..dstart + dlen) else {
            continue;
        };
        // 只认 64 位小端 Mach-O / 64-bit LE Mach-O only
        if data.len() < 32 || data[..4] != [0xcf, 0xfa, 0xed, 0xfe] {
            continue;
        }
        let ncmds = u32::from_le_bytes(data[16..20].try_into().unwrap()) as usize;
        let mut lc = 32usize;
        let (mut symoff, mut nsyms, mut stroff, mut strsize) = (0usize, 0usize, 0usize, 0usize);
        for _ in 0..ncmds {
            if lc + 8 > data.len() {
                break;
            }
            let cmd = u32::from_le_bytes(data[lc..lc + 4].try_into().unwrap());
            let csz = u32::from_le_bytes(data[lc + 4..lc + 8].try_into().unwrap()) as usize;
            if cmd == 0x2 && lc + 24 <= data.len() {
                // LC_SYMTAB / LC_SYMTAB
                symoff = u32::from_le_bytes(data[lc + 8..lc + 12].try_into().unwrap()) as usize;
                nsyms = u32::from_le_bytes(data[lc + 12..lc + 16].try_into().unwrap()) as usize;
                stroff = u32::from_le_bytes(data[lc + 16..lc + 20].try_into().unwrap()) as usize;
                strsize = u32::from_le_bytes(data[lc + 20..lc + 24].try_into().unwrap()) as usize;
            }
            lc = lc.saturating_add(csz.max(8));
        }
        if nsyms == 0 || symoff + nsyms * 16 > data.len() || stroff + strsize > data.len() {
            continue;
        }
        for i in 0..nsyms {
            let n = symoff + i * 16;
            let strx = u32::from_le_bytes(data[n..n + 4].try_into().unwrap()) as usize;
            let ntype = data[n + 4];
            if strx == 0 || strx >= strsize {
                continue;
            }
            if ntype & 0xe0 != 0 || ntype & 0x10 != 0 {
                continue; // N_STAB / N_PEXT 不参与 / skip stab & private-extern
            }
            if ntype & 0x01 == 0 || ntype & 0x0e == 0 {
                continue; // 只要外部且已定义 / extern ∧ defined only
            }
            let s = stroff + strx;
            let e = match data[s..stroff + strsize].iter().position(|c| *c == 0) {
                Some(k) => s + k,
                None => continue,
            };
            out.insert(String::from_utf8_lossy(&data[s..e]).into_owned());
        }
    }
    out
}

/// nm 里是否有匹配模式行的符号（[TtWw]/_? 前缀）/ whether nm output has a
/// defined/weak symbol matching the name (with optional _ prefix)
fn nm_has(lib: &Path, sym: &str, dir: &Path) -> bool {
    crate::ar::has_sym(lib, sym, dir)
}

/// ELF 归档的强全局定义集（nm --defined-only 的大写
/// T/D/R/B/G/S/A 行 + i ifunc + u GNU_UNIQUE——这些撞名才会触发
/// multiple definition；W/V 弱符号与 C common 本就合法共存、
/// 小写局部名跨归档不可见，全都不进）/ strong-global defined set
/// of an ELF archive (uppercase T/D/R/B/G/S/A rows of
/// nm --defined-only plus 'i' ifunc and 'u' GNU_UNIQUE — only these
/// can fire multiple-definition; W/V weaks and C commons coexist
/// legally and lowercase locals are invisible across archives, so
/// all are excluded)
fn elf_def_names(lib: &Path, dir: &Path) -> std::collections::BTreeSet<String> {
    let out =
        sys::capture("nm", &["--defined-only", &lib.to_string_lossy()], dir).unwrap_or_default();
    out.lines()
        .filter(|l| {
            l.split_whitespace()
                .nth(1)
                .map(|t| t.len() == 1 && "TDRBGSAIiu".contains(t))
                .unwrap_or(false)
        })
        .filter_map(|l| l.split_whitespace().nth(2))
        .map(String::from)
        .collect()
}

/// linux 全量撞名审计：-Wl,--allow-multiple-definition 会把"两个
/// 强定义"静默成"首册胜出"——谁的第二份被丢进垃圾桶无人知晓，
/// 同名不同码时甚至可能选错实现（zmq∩ssh 的 sha1_init 实证）。本
/// 函数把旗标掩盖的世界照出来：prefix 全部 .a + gcc 尾链会真用的
/// 系统归档（-print-file-name 解析 libc/libm/libstdc++/libgcc/
/// libgomp 等），逐符号枚举提供方，>1 提供者的全量落日志。
/// 只诊断不手术——报告回来的白名单外撞名决定摘旗标的时机 /
/// linux full-collision audit: -Wl,--allow-multiple-definition
/// silently turns "two strong definitions" into "first archive
/// wins" — nobody ever sees whose second copy got binned, and
/// same-name-different-code can pick the wrong impl (zmq∩ssh
/// sha1_init, empirical). This fn illuminates what the flag
/// hides: every prefix .a plus the system archives the gcc tail
/// actually links (libc/libm/libstdc++/libgcc/libgomp... resolved
/// via -print-file-name), enumerating providers per symbol and
/// dumping every multi-provider one. Diagnostic only — the
/// whitelist-surplus collisions it reports decide when the flag
/// can come off
fn audit_dup_defs(libdir: &Path, dir: &Path) {
    let e = sys::env();
    // 符号 -> 提供方清单（prefix 用文件名，系统归档加 sys: 前缀）/
    // symbol -> provider list (prefix archives by filename, system
    // archives with a sys: prefix)
    let mut prov: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut scanned = 0usize;
    let mut feed = |p: &Path, label: &str| {
        let defs = elf_def_names(p, dir);
        if defs.is_empty() {
            log::warn(&format!(
                "[extras] audit: {label} yielded no strong defs (nm failed?)"
            ));
        }
        for s in defs {
            prov.entry(s).or_default().push(label.to_string());
        }
        scanned += 1;
    };
    if let Ok(rd) = std::fs::read_dir(libdir) {
        for en in rd.flatten() {
            let n = en.file_name().to_string_lossy().to_string();
            if n.ends_with(".a") {
                feed(&en.path(), &n);
            }
        }
    }
    for l in [
        "libc.a",
        "libm.a",
        "libpthread.a",
        "libdl.a",
        "librt.a",
        "libresolv.a",
        "libatomic.a",
        "libgomp.a",
        "libstdc++.a",
        "libgcc.a",
        "libgcc_eh.a",
    ] {
        let r = sys::capture(&e.cc, &["-print-file-name", l], dir).unwrap_or_default();
        let r = r.trim().replace('\r', "");
        let p = Path::new(&r);
        if p.is_file() {
            feed(p, &format!("sys:{l}"));
        }
    }
    let dups: Vec<(&String, &Vec<String>)> = prov
        .iter()
        .filter(|(_, v)| {
            // 同一提供方只出现一次不算撞（BTreeMap 的 push 可能重名
            // 追加——同册内部撞名是另一层病灶，nm 成员级粒度才可
            // 见，暂不在本审计内）/ a single provider listed once is
            // no collision (push can append duplicates — intra-
            // archive same-name defs are a different lesion only
            // visible at member granularity, out of this audit's
            // scope)
            v.iter().collect::<std::collections::BTreeSet<_>>().len() > 1
        })
        .collect();
    log::log(&format!(
        "[extras] audit: scanned {scanned} archives, {} unique strong defs, \
         {} multi-provider symbol(s) masked by --allow-multiple-definition",
        prov.len(),
        dups.len()
    ));
    // 先按"提供方对"聚合——上万撞名里逐符号列举必被 cap 吞掉大头
    // （实证：arm64-legacy 13608 撞名只见前 300），对级计数几行就照出
    // 家系分布（vendor 拷贝、内建例程族、误并依赖），再落逐符号细节 /
    // aggregate by provider pair first — a symbol-by-symbol dump at
    // tens of thousands of entries gets decapitated by the cap
    // (empirical: 13608 collisions on arm64-legacy, only 300 visible);
    // pair-level counts expose the family distribution in a handful of
    // lines — vendored copies, builtin families, mis-merged deps — the
    // per-symbol detail follows
    let mut pairs: std::collections::BTreeMap<Vec<String>, usize> =
        std::collections::BTreeMap::new();
    for (_, libs) in &dups {
        let mut u: Vec<String> = libs.iter().map(|s| s.to_string()).collect();
        u.sort();
        u.dedup();
        *pairs.entry(u).or_insert(0) += 1;
    }
    let mut pv: Vec<(Vec<String>, usize)> = pairs.into_iter().collect();
    pv.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    for (libs, n) in &pv {
        log::log(&format!(
            "[extras] audit pair {}: {n} shared symbol(s)",
            libs.join(" ∩ ")
        ));
    }
    const CAP: usize = 300;
    for (s, libs) in dups.iter().take(CAP) {
        log::warn(&format!("[extras] dupdef {s} <- {}", libs.join(", ")));
    }
    if dups.len() > CAP {
        log::warn(&format!(
            "[extras] audit: ... and {} more dupdef symbols beyond the {CAP}-line cap",
            dups.len() - CAP
        ));
    }
}

/// postfix 专属显迹 libs_private：目标 .pc 缺席时落一行跳过；token 已在
/// 文件里落一行已存在——postfix.log 是 .pc 修补的唯一现场，"没动这个
/// 文件、为什么没动"与"动了什么"一样要能查 / postfix-only traced
/// libs_private: log a skip line when the target .pc is absent and an
/// already-present line for carried tokens — postfix.log is the sole
/// scene of .pc surgery, so "untouched, and why" must be as auditable
/// as "touched"
fn libs_private_tr(name: &str, libs: &[&str]) {
    let f = pkgcfg::pc_file(name);
    if !f.is_file() {
        log::log(&format!(
            "[extras] postfix: {name}.pc absent — {} skipped",
            libs.join(" ")
        ));
        return;
    }
    let mut pending: Vec<&str> = Vec::new();
    for t in libs {
        if pkgcfg::token_present(&f, t) {
            log::log(&format!("[extras] postfix: {name}.pc already carries {t}"));
        } else {
            pending.push(*t);
        }
    }
    pkgcfg::libs_private(name, &pending);
}

/// iconv 传染归一：凡 .pc 的 -l 所名归档内含改名符号 libiconv（vendored
/// iconv.h 把 iconv 宏改名 libiconv——选它是因为 glibc iconv 在静态
/// 二进制里 dlopen gconv 拖入双 glibc 必崩，iconv 配方故必居首），而
/// .pc 自身没写 -liconv 的，给 Libs.private 补上。上游构建系统在
/// "libc 有 iconv"时从不记录 -liconv，可对象又全按改名后的名字调
/// ——库间链接者必死（实证：linux-arm64-legacy 上 cargo 链的
/// rsvg-convert 撞上 libxml2.a/libglib-2.0.a 的 libiconv_open 未定义；
/// 26.04 腿靠旧快照 cached 侥幸，ffmpeg 本体由 extra-libs 尾部
/// -liconv 罩着）。三处都要跑：extras 起头（恢复快照来的坏 pc 赶在
/// 配方探测前愈合）、每配方验收后（本轮新产归档赶在下游配方探测前
/// 归一）、postfix（快照持久化与 ffmpeg configure 的兜底）。
/// `cache` 以 (归档, 长度, mtime) 记忆扫描结果——同归档不重复读，
/// 重建覆盖写（mtime 变）自动重扫 / iconv contagion normalize:
/// whenever an archive named by a .pc's -l flag carries the renamed
/// libiconv symbols (the vendored iconv.h macro-renames iconv ->
/// libiconv, chosen because glibc iconv would dlopen gconv into a
/// dual-glibc SIGFPE inside a static binary — hence the iconv recipe
/// builds first), append -liconv to that .pc's Libs.private when
/// absent. Upstream build systems never record -liconv once "libc has
/// iconv" checks out, yet the objects still call the renamed names —
/// any inter-library linker dies (empirical: cargo-linked
/// rsvg-convert on linux-arm64-legacy hit undefined libiconv_open
/// from libxml2.a / libglib-2.0.a; the 26.04 leg got lucky on a
/// cached snapshot, and ffmpeg's own link rides the tail -liconv in
/// extra-libs). Runs at three points: stage entry (heals damaged
/// snapshot .pc files before any recipe probes them), after each
/// recipe's acceptance (normalizes archives produced this run
/// before downstream recipes probe them), and postfix (snapshot
/// persistence + ffmpeg configure backstop). `cache` memoizes by
/// (archive, len, mtime) so a rebuilt archive (new mtime) rescans
/// automatically
fn heal_iconv_contagion(prefix: &Path, cache: &mut HashMap<(PathBuf, u64, u64), bool>) {
    let libdir = prefix.join("lib");
    // 提供者缺席时别补旗标——补了 static_libs_ok 反而探出不可解
    // -liconv / don't append the flag when the provider is absent —
    // an unresolvable -liconv would fail static_libs_ok
    if !libdir.join("libiconv.a").is_file() {
        return;
    }
    for pcf in [
        libdir.join("pkgconfig"),
        prefix.join("share").join("pkgconfig"),
    ]
    .into_iter()
    .flat_map(|d| fsx::walk(&d))
    .filter(|p| p.extension().map(|x| x == "pc").unwrap_or(false))
    {
        let c = fsx::read(&pcf);
        // 旗标在哪条字段都算已携带——Libs/Libs.private 任一满足可解
        // / the flag counts as carried wherever it sits — either Libs
        // or Libs.private satisfies resolution
        if c.split_whitespace().any(|t| t == "-liconv") {
            continue;
        }
        let mut dirty = false;
        for tok in c.split_whitespace() {
            let Some(n) = tok.strip_prefix("-l") else {
                continue;
            };
            let name = match n.strip_prefix(':') {
                Some(f) => f.to_string(),
                None if n.is_empty() => continue,
                None => format!("lib{n}.a"),
            };
            // 提供者自身不参与判定 / the provider itself is not a consumer
            if name == "libiconv.a" || name == "libcharset.a" {
                continue;
            }
            let a = libdir.join(&name);
            // (归档, 长度, mtimeµs) 作键——重建覆盖写的归档 mtime 变则
            // 自动重扫 / keyed on (archive, len, mtime-µs): an archive
            // rewritten in place rescans via the changed mtime
            let key = std::fs::metadata(&a).ok().and_then(|m| {
                m.modified().ok().and_then(|t| {
                    t.duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|d| (a.clone(), m.len(), d.as_micros() as u64))
                })
            });
            let Some(key) = key else {
                continue;
            };
            let has = *cache.entry(key).or_insert_with(|| {
                std::fs::read(&a)
                    .map(|b| b.windows(8).any(|w| w == b"libiconv"))
                    .unwrap_or(false)
            });
            if has {
                dirty = true;
                break;
            }
        }
        if dirty {
            log::log(&format!(
                "[extras] {} gets -liconv (archives carry libiconv refs)",
                pcf.file_name().unwrap_or_default().to_string_lossy()
            ));
            // 直写命中的文件——libs_private 按名寻址只够着
            // lib/pkgconfig，share/pkgconfig 的件会落空 / write the
            // found file directly — the name-addressed libs_private only
            // reaches lib/pkgconfig, share/pkgconfig hits would miss
            let mut c2 = c.clone();
            let line = "Libs.private:";
            if let Some(pos) = c2.find(line) {
                let end = c2[pos..].find('\n').map(|i| pos + i).unwrap_or(c2.len());
                c2.insert_str(end, " -liconv");
            } else {
                if !c2.ends_with('\n') {
                    c2.push('\n');
                }
                c2.push_str("Libs.private: -liconv\n");
            }
            let _ = std::fs::write(&pcf, c2);
        }
    }
}

/// extras_postfix：对已装归档和 .pc 文件做去重/修补——针对单个配方看不
/// 见的链接期问题 / dedup/fixup pass over the installed archives and pc
/// files for link-time problems no single recipe can see
fn postfix() -> Result<(), String> {
    let e = sys::env();
    let libdir = e.prefix_win.join("lib");
    let work = e.work.clone();
    // 起止两行必须无条件落——全部分支都跳过时这是 run_tee 落进
    // postfix.log 的唯一字节，空文件跟"根本没跑"无法区分
    // the start/end pair must be unconditional — when every branch skips
    // they are the only bytes run_tee lands in postfix.log, and an empty
    // file is indistinguishable from "never ran"
    log::log(&format!(
        "[extras] postfix: start — .pc metadata + archive fixups under {}",
        e.prefix
    ));

    // macOS Rust dedup（librav1e/librsvg Mach-O 符号改名）在平台模块实现
    // ——windows 的 COFF 去重在本函数尾部调 windows_deps::fixup /
    // the macOS Rust dedup lives in the platform module; Windows COFF
    // dedup is invoked at the tail of this fn via windows_deps::fixup
    let _ = work;

    // libdc1394-2 的上游 .pc 哪儿都不列 raw1394 / upstream libdc1394-2.pc
    // lists raw1394 nowhere
    libs_private_tr("libdc1394-2", &["-lraw1394"]);

    // 上游 .pc 忘记运行时的 C++ 库 / C++ libraries whose .pc forgets the
    // runtime (CXXRT is -lstdc++ on GNU toolchains, -lc++ elsewhere)
    for pc in [
        "lensfun",
        "zimg",
        "libgme",
        "libaribcaption",
        "chromaprint",
        "libchromaprint",
        "whisper",
        // libjxl 全 C++：libjxl_threads.pc 不带 C++ 运行时，--enable-libjxl
        // 显式声明下链测一死 configure 整体中止（实证：linux 的
        // std::__throw_system_error/std::thread 未解析）/ libjxl is all
        // C++: libjxl_threads.pc forgets the C++ runtime, and with an
        // explicit --enable-libjxl a failed link test aborts configure
        // outright (empirical: unresolved std::__throw_system_error /
        // std::thread on linux)
        "libjxl",
        "libjxl_threads",
        // svm.cpp 拉进 vtable/__gxx_personality 全套 / svm.cpp drags in
        // vtable and __gxx_personality references
        "libvmaf",
        // 整个 codec 是 C++（SceneChangeDetection/VAACalculation…）/
        // the whole codec is C++ (SceneChangeDetection, VAACalculation...)
        "openh264",
    ] {
        libs_private_tr(pc, &[&e.cxxrt]);
    }
    // libsrt 按配方编了 cryspr-mbedtls——.pc 只字不提 crypto 归档 /
    // libsrt compiles cryspr-mbedtls per the recipe — its .pc never
    // mentions the crypto archives
    libs_private_tr(
        "srt",
        &["-lmbedtls", "-lmbedx509", "-lmbedcrypto", &e.cxxrt],
    );
    libs_private_tr("twolame", &["-lm"]);
    // soxr WITH_OPENMP 拖入 omp_* 尾巴。只在 linux 修 .pc：windows 的
    // pacman soxr.pc 本就带 -lgomp，而 FFmpeg 对 libsoxr 是裸 -lsoxr
    // 链测不查 .pc——windows 侧的解药在 windows_common 的 extra-libs
    // （gomp 探测）；macOS 自有配方关了 OpenMP / soxr's WITH_OPENMP
    // drags omp_* tails. Patch the .pc on linux only: pacman's
    // windows soxr.pc already carries -lgomp, and FFmpeg probes
    // libsoxr with a bare -lsoxr link test that never consults a .pc —
    // the windows remedy lives in windows_common's extra-libs (the
    // gomp probe); macOS's own soxr recipe disables OpenMP
    if e.os == sys::Os::Linux {
        libs_private_tr("soxr", &["-lgomp", "-lm"]);
    }

    // iconv 传染归一（语义见 heal_iconv_contagion）/ iconv contagion
    // normalize (see heal_iconv_contagion)
    heal_iconv_contagion(&e.prefix_win, &mut Default::default());

    // macOS 的"同名同码"撞名只能靠归档手术——ld64 早把
    // -multiply_defined 打成 obsolete 直接忽略（实证：ffmpeg_g/ffplay_g
    // 链接 297 个 duplicate symbols）。两对：librav1e∩librsvg-2 嵌同一
    // rustc 的 std/alloc 单态化对象；libxevd∩libxeve 共享 mc/recon 源。
    // byte_rename 把 b 册里的交集符号等长改名（_…→z…）——引用与定义
    // 同步迁移，b 册自洽且与 a 册零碰撞（与 windows 的 redefine_sym
    // 同效，Mach-O 等价物）/
    // macOS same-name same-code collisions can only be cured by archive
    // surgery — ld64 long ago declared -multiply_defined obsolete and
    // ignores it (empirical: 297 duplicate symbols at the ffmpeg_g /
    // ffplay_g links). Two pairs: librav1e ∩ librsvg-2 embed one rustc's
    // std/alloc monomorphs; libxevd ∩ libxeve share mc/recon sources;
    // libzmq ∩ libssh collide on _sha1_init (zmq's bundled sha1.c vs
    // libssh's md_mbedcrypto adapter).
    // `nmedit -R` localizes the intersecting symbols in the second
    // archive — a local symbol escapes cross-archive resolution,
    // intra-archive references keep their own copy, and external
    // references resolve against the other archive's identical
    // definitions (same effect as windows' redefine_sym; the Mach-O
    // equivalent)
    if e.os == sys::Os::Mac {
        // 先修自洽性再 dedup：新 rustc 把 __rustc shim 发成局部符号，
        // 裸 -lrav1e 链测全家 undefined。提升为全局后它进 shared，
        // 随 byte_rename 与引用同步迁移 / fix self-consistency before
        // dedup: new rustc emits __rustc shims local so the bare -lrav1e
        // test dies; once global they enter `shared` and migrate with
        // their references under byte_rename
        for l in ["librav1e.a", "librsvg-2.a", "libdovi.a"] {
            let p = libdir.join(l);
            if !p.is_file() {
                continue;
            }
            match macho_export_shim_defs(&p) {
                Ok(0) => {}
                Ok(n) => {
                    let _ = sys::run(&e.ranlib, &[&p.to_string_lossy()], &e.work);
                    log::log(&format!(
                        "[extras] promoted {n} local def(s) to external in {l} \
                         (__rustc shim locality)"
                    ));
                }
                Err(why) => log::warn(&format!("[extras] shim promote on {l}: {why}")),
            }
        }
        // (a, b, letter)：a 册保留原名，b 册交集符号的首字符 '_' 换成
        // letter——libzmq∩libssh 撞 _sha1_init（zmq 自带 sha1.c vs
        // libssh 的 md_mbedcrypto 适配器），b 册选 libssh：其
        // sha1_init 只是内部胶水，zmq 保留规范名。rust 三角要求逐册
        // 字母相异：rav1e 用 z、dovi 用 y——三册共有符号经前两对改
        // 名后在 rav1e 是 z 形、在 dovi 是 y 形，第三对扫描天然不相
        // 交；若同用 z，两边 z 名重新撞上且因缺 '_' 前缀被跳过死守
        // （mac ffmpeg_g 链接 _rust_eh_personality duplicate 实证）
        // / (a, b, letter): a keeps its names; the leading '_' of b's
        // intersecting symbols becomes letter — libzmq∩libssh collide
        // on _sha1_init (zmq's bundled sha1.c vs libssh's
        // md_mbedcrypto adapter); b is libssh whose sha1_init is only
        // internal glue while zmq keeps the canonical name. The rust
        // triangle demands per-archive letters: z for rav1e, y for
        // dovi — triple-common symbols end up z-shaped in rav1e and
        // y-shaped in dovi after the first two pairs, so the third
        // pair's scan never intersects; sharing one letter would
        // re-collide the z-names, which then get skipped for lacking
        // the '_' prefix (empirical: _rust_eh_personality duplicate
        // at the mac ffmpeg_g link)
        for (a, b, letter) in [
            ("libxevd.a", "libxeve.a", 'z'),
            ("librsvg-2.a", "librav1e.a", 'z'),
            ("libzmq.a", "libssh.a", 'z'),
            ("librsvg-2.a", "libdovi.a", 'y'),
            ("librav1e.a", "libdovi.a", 'y'),
        ] {
            let (pa, pb) = (libdir.join(a), libdir.join(b));
            if !(pa.is_file() && pb.is_file()) {
                log::log(&format!(
                    "[extras] dedup pair {a}∩{b}: an archive is absent; skipped"
                ));
                continue;
            }
            // 外部定义集自解析枚举（macho_def_names）：`nm -g` 在
            // 4000+ 成员的 librsvg-2.a 上漏报——真实 shared 933 它只
            // 给 376，dedup 腰斩后 ffmpeg 终链 894 个 duplicate（实证）
            // / external-def sets come from self-parsed enumeration
            // (macho_def_names): `nm -g` under-reports on the 4000+-
            // member librsvg-2.a — 933 truly shared vs 376 emitted,
            // leaving 894 duplicates at the final ffmpeg link
            // (empirical)
            let sa = macho_def_names(&pa);
            let sb = macho_def_names(&pb);
            if sa.is_empty() || sb.is_empty() {
                log::log(&format!(
                    "[extras] dedup pair {a}∩{b}: defined sets {} vs {}; skipped",
                    sa.len(),
                    sb.len()
                ));
                continue;
            }
            let shared: Vec<String> = sa.intersection(&sb).cloned().collect();
            if shared.is_empty() {
                log::log(&format!(
                    "[extras] dedup pair {a}∩{b}: no shared symbols; skipped"
                ));
                continue;
            }
            // 等长字节改名而非 nmedit -R：-R 是把定义从符号表整个删掉
            // ——rav1e 单测 -lrav1e 里本册引用当场 undefined（实证：
            // __rustc 单态化全灭）。byte_rename 把每个共享名在 b 册
            // 改成等长新名（首字符 _ -> z，strtab 偏移原样），引用与
            // 定义同步迁移，b 册自洽且与 a 册零碰撞；nm 误报的幽灵名
            // 在字节层找不到就天然跳过，不需要重试循环 /
            // equal-length byte rename instead of nmedit -R: -R
            // deletes definitions from the symbol table outright —
            // rav1e's own references went undefined in the standalone
            // -lrav1e test (empirical: __rustc monomorphs massacred).
            // byte_rename swaps every shared name inside b for a
            // same-length new one (leading _ -> z so strtab offsets
            // stay valid); references and definitions migrate together
            // leaving b self-consistent and collision-free vs a.
            // nm's ghost reports simply never appear at byte level —
            // no retry loop needed
            let mut pairs: Vec<(String, String)> = Vec::new();
            for s in &shared {
                if !s.starts_with('_') {
                    log::warn(&format!(
                        "[extras] {a}∩{b}: shared name '{s}' lacks '_' prefix; skipped"
                    ));
                    continue;
                }
                let tgt = format!("{letter}{}", &s[1..]);
                // 哨兵：目标名在任何一册已定义就跳过（同 windows 版）
                // sentinel: skip when the target name is already
                // defined in either archive (same rule as the windows
                // variant)
                if sa.contains(&tgt) || sb.contains(&tgt) {
                    log::warn(&format!(
                        "[extras] {a}∩{b}: skip '{s}' — target '{tgt}' already defined"
                    ));
                    continue;
                }
                pairs.push((s.clone(), tgt));
            }
            if pairs.is_empty() {
                continue;
            }
            let refs: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(o, n)| (o.as_str(), n.as_str()))
                .collect();
            let n = byte_rename(&pb, &refs, &e.work)?;
            if n > 0 {
                let _ = sys::run(&e.ranlib, &[&pb.to_string_lossy()], &e.work);
            }
            log::log(&format!(
                "[extras] renamed {} {a}-shared symbol(s) in {b} across {n} member(s) \
                 (_… -> {letter}…)",
                pairs.len()
            ));
        }
    }

    // linux 的三对"同名"撞名——与 mac/windows 同源：libxevd∩libxeve 共
    // 享 mc/recon 源（padding/prefetch_for_mc…）；librsvg-2∩librav1e
    // 嵌同一 rustc 的 std/alloc 单态化；libzmq∩libssh 撞 sha1_init
    // 一族（zmq 自带 sha1.c vs libssh md_mbedcrypto 胶水——实现不同，
    // -Wl,--allow-multiple-definition 的"首册静默胜出"在这里可能选
    // 错实现，不只是链接洁癖）。与 mac 相同的语义：b 册交集符号等长
    // 改名，首字符换 z/y/x/q 中第一个不与两册现存名冲突的——ELF 无
    // 前导下划线，故换首字符而非前缀 / linux's three same-name
    // collision pairs — same sources as mac/windows: libxevd∩libxeve
    // share mc/recon sources (padding, prefetch_for_mc...);
    // librsvg-2∩librav1e embed one rustc's std/alloc monomorphs;
    // libzmq∩libssh collide on the sha1_init family (zmq's bundled
    // sha1.c vs libssh's md_mbedcrypto glue — DIFFERENT
    // implementations, so --allow-multiple-definition's
    // first-archive-wins can silently pick the wrong impl — not mere
    // link hygiene). Same semantics as mac: rename b's intersecting
    // symbols equal-length, first char swapped to whichever of
    // z/y/x/q doesn't collide in either archive — ELF has no leading
    // underscore so we mutate the first char rather than a prefix
    // rust 三角（rsvg/rav1e/dovi）在 linux 靠 z/y/x/q 首自由候选自
    // 愈：三册共有符号在 rav1e、dovi 经前两对各改名为 z 形后重新
    // 相撞，第三对扫描把它们当普通交集再改一次（z 撞车则落 y）——
    // 无需逐册固定字母 / the rust triangle (rsvg/rav1e/dovi) heals
    // itself on linux through the z/y/x/q first-free-candidate scan:
    // triple-common symbols re-collide in z-shape after the first two
    // pairs rename them in rav1e and dovi, and the third pair simply
    // treats those as ordinary intersections and renames once more
    // (falling to y when z collides) — no fixed per-archive letters
    // needed
    if e.os == sys::Os::Linux {
        for (a, b) in [
            ("libxevd.a", "libxeve.a"),
            ("librsvg-2.a", "librav1e.a"),
            ("libzmq.a", "libssh.a"),
            ("librsvg-2.a", "libdovi.a"),
            ("librav1e.a", "libdovi.a"),
        ] {
            let (pa, pb) = (libdir.join(a), libdir.join(b));
            if !(pa.is_file() && pb.is_file()) {
                continue;
            }
            let sa = elf_def_names(&pa, &e.work);
            let sb = elf_def_names(&pb, &e.work);
            if sa.is_empty() || sb.is_empty() {
                log::log(&format!(
                    "[extras] dedup pair {a}∩{b}: defined sets {} vs {}; skipped",
                    sa.len(),
                    sb.len()
                ));
                continue;
            }
            let shared: Vec<String> = sa.intersection(&sb).cloned().collect();
            if shared.is_empty() {
                log::log(&format!(
                    "[extras] dedup pair {a}∩{b}: no shared symbols; skipped"
                ));
                continue;
            }
            let mut pairs: Vec<(String, String)> = Vec::new();
            for s in &shared {
                if s.len() < 2 {
                    log::warn(&format!(
                        "[extras] {a}∩{b}: shared name '{s}' too short to rename; skipped"
                    ));
                    continue;
                }
                // 首个不与两册现存名冲突的候选首字符 / first
                // candidate initial that collides in neither
                // archive
                let tgt = ['z', 'y', 'x', 'q']
                    .iter()
                    .map(|c| format!("{c}{}", &s[1..]))
                    .find(|t| !sa.contains(t) && !sb.contains(t));
                let Some(tgt) = tgt else {
                    log::warn(&format!(
                        "[extras] {a}∩{b}: no free rename target for '{s}'; skipped"
                    ));
                    continue;
                };
                pairs.push((s.clone(), tgt));
            }
            if pairs.is_empty() {
                continue;
            }
            let refs: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(o, n)| (o.as_str(), n.as_str()))
                .collect();
            let n = byte_rename(&pb, &refs, &e.work)?;
            if n > 0 {
                let _ = sys::run(&e.ranlib, &[&pb.to_string_lossy()], &e.work);
            }
            log::log(&format!(
                "[extras] renamed {} {a}-shared symbol(s) in {b} across {n} member(s) \
                 (first char -> z/y/x/q)",
                pairs.len()
            ));
        }
    }

    // GnuTLS 的 ARM AES 汇编与 OpenSSL aesv8-armx 同源——导出 aes_v8_* 名
    // 完全相同，静态链接撞车。等长改名 aes_v8_ -> gnaes8_
    // GnuTLS's ARM AES asm and OpenSSL's aesv8-armx come from the same
    // cryptogams sources — identical aes_v8_* exports that collide in a
    // static link. Equal-length rename aes_v8_ -> gnaes8_.
    let gntls = libdir.join("libgnutls.a");
    if gntls.is_file() && nm_has(&gntls, "aes_v8_set_encrypt_key", &e.work) {
        match byte_rename(&gntls, &[("aes_v8_", "gnaes8_")], &e.work) {
            Ok(n) if n > 0 => {
                let _ = sys::run(&e.ranlib, &[&gntls.to_string_lossy()], &e.work);
                log::log(&format!(
                    "[extras] renamed aes_v8_*->gnaes8_* in libgnutls.a ({n} members)"
                ));
            }
            _ => log::warn("could not rename aes_v8_* in libgnutls.a"),
        }
    }

    // codec2 与 speex 的 lsp.c 都导出 lpc_to_lsp/lsp_to_lpc——外来归档
    // （BtbN 的 codec2）仍带冲突名 / codec2's and speex's lsp.c both export
    // lpc_to_lsp/lsp_to_lpc — archives arriving any other way still carry
    // the clashing names
    let cdc2 = libdir.join("libcodec2.a");
    if cdc2.is_file()
        && nm_has(&cdc2, "lpc_to_lsp", &e.work)
        && !nm_has(&cdc2, "codec2_lpc_to_lsp", &e.work)
        && let Ok(n) = byte_rename(
            &cdc2,
            &[("lpc_to_lsp", "c2_lpc2lsp"), ("lsp_to_lpc", "c2_lsp2lpc")],
            &e.work,
        )
        && n > 0
    {
        let _ = sys::run(&e.ranlib, &[&cdc2.to_string_lossy()], &e.work);
        log::log(&format!(
            "[extras] namespaced lpc_to_lsp/lsp_to_lpc in libcodec2.a ({n} members)"
        ));
    }

    // libflite.a 可能缺少其头文件只声明的 extern 定义——哪个引用悬空补哪个
    // libflite.a can lack the extern definitions its headers only declare —
    // provide whichever references dangle
    let fl = libdir.join("libflite.a");
    if fl.is_file() {
        let mut src = String::new();
        if !nm_has(&fl, "c99_snprintf", &e.work) && nm_undef(&fl, "c99_snprintf", &e.work) {
            src.push_str(
                "#include <stdio.h>\n#include <stdarg.h>\nint c99_snprintf(char *str, size_t size, const char *format, ...)\n{\n    int count;\n    va_list ap;\n    va_start(ap, format);\n    count = vsnprintf(str, size, format, ap);\n    va_end(ap);\n    return count;\n}\n",
            );
        }
        if !nm_has(&fl, "ts_utf8_sequence_length", &e.work)
            && nm_undef(&fl, "ts_utf8_sequence_length", &e.work)
        {
            src.push_str(
                "int ts_utf8_sequence_length(char c0)\n{\n    return (( 0xE5000000 >> (( c0 >> 3 ) & 0x1E )) & 3 ) + 1;\n}\n",
            );
        }
        if !src.is_empty() {
            let tmp = e.work.join("fliteshim");
            let _ = std::fs::create_dir_all(&tmp);
            let c = tmp.join("fliteshim.c");
            let o = tmp.join("fliteshim.o");
            let _ = std::fs::write(&c, &src);
            if sys::run(
                &e.cc,
                &[
                    "-O2",
                    "-c",
                    &c.to_string_lossy(),
                    "-o",
                    &o.to_string_lossy(),
                ],
                &tmp,
            )
            .unwrap_or(1)
                == 0
                && sys::run(
                    &e.ar,
                    &["rcs", &fl.to_string_lossy(), &o.to_string_lossy()],
                    &tmp,
                )
                .unwrap_or(1)
                    == 0
            {
                log::log("[extras] added missing extern definitions to libflite.a");
            }
            fsx::rm_rf(&tmp);
        }
    }

    // FFmpeg 引用 <pocketsphinx/pocketsphinx.h>，上游平铺装——桥接布局
    // FFmpeg includes <pocketsphinx/pocketsphinx.h> but upstream installs it
    // flat — bridge the layout
    let pslib = libdir.join("libpocketsphinx.a");
    let psh_flat = e.prefix_win.join("include").join("pocketsphinx.h");
    let psh = e
        .prefix_win
        .join("include")
        .join("pocketsphinx")
        .join("pocketsphinx.h");
    if pslib.is_file()
        && psh_flat.is_file()
        && !psh.is_file()
        && fsx::install(&psh_flat, &psh).is_ok()
    {
        log::log("[extras] bridged pocketsphinx.h into include/pocketsphinx/");
    }
    // v5 头把 cmd_ln_t 改名 ps_config_t——重新声明旧 API（cmd_ln_free_r
    // 已删除，映射到 ps_config_free）/ v5 headers renamed cmd_ln_t to
    // ps_config_t — redeclare the old API (cmd_ln_free_r is gone, map it
    // to ps_config_free)
    if psh.is_file()
        && fsx::contains(&psh, "ps_config_t")
        && !fsx::contains(&psh, "ps_config_t cmd_ln_t")
    {
        let shim = "\n/* ffmpeg-build compat: pocketsphinx v5 renamed cmd_ln_t to ps_config_t in\n * the installed headers, but libpocketsphinx still exports cmd_ln_parse_r\n * which FFmpeg's af_asr.c calls. Re-declare the old API; cmd_ln_free_r no\n * longer exists upstream, so map it to the identical ps_config_free. */\n#ifndef FFB_POCKETSPHINX_CMDLN_COMPAT\n#define FFB_POCKETSPHINX_CMDLN_COMPAT\ntypedef ps_config_t cmd_ln_t;\ncmd_ln_t *cmd_ln_parse_r(cmd_ln_t *inout_cmdln, const ps_arg_t *defn,\n                         int argc, char *argv[], int strict);\n#define cmd_ln_free_r(config) ps_config_free(config)\n#endif /* FFB_POCKETSPHINX_CMDLN_COMPAT */\n";
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&psh) {
            let _ = f.write_all(shim.as_bytes());
            log::log("[extras] re-declared pre-v5 cmd_ln_* API on pocketsphinx/pocketsphinx.h");
        }
    }

    // leptonica 的 *io.c 引用 opj_/WebP/png/jpeg/TIFF/DGif——.pc 要拖上
    // 存在的前缀归档 / leptonica's *io.c objects reference opj_*/WebP*/
    // png_*/jpeg_*/TIFF*/DGif* — the .pc must drag the prefix archives along
    for l in [
        "openjp2", "webp", "webpmux", "sharpyuv", "png16", "png", "jpeg", "tiff", "gif", "z", "m",
    ] {
        if libdir.join(format!("lib{l}.a")).is_file() {
            libs_private_tr("lept", &[&format!("-l{l}")]);
            libs_private_tr("leptonica", &[&format!("-l{l}")]);
        }
    }

    // codec2/flite 上游不发 .pc——归档在而描述符缺席时合成最小的一份
    // neither codec2 nor flite ships a .pc upstream — synthesize a minimal
    // one when the archive is here without its descriptor
    let pcdir = libdir.join("pkgconfig");
    fsx::install_d(&pcdir)?;
    if !pcdir.join("codec2.pc").is_file() && libdir.join("libcodec2.a").is_file() {
        fsx::write(
            &pcdir.join("codec2.pc"),
            &format!(
                "prefix={}\nlibdir=${{prefix}}/lib\nincludedir=${{prefix}}/include\nName: codec2\nDescription: low bit rate speech codec\nVersion: 1.2.0\nLibs: -L${{libdir}} -lcodec2\nLibs.private: -lm\nCflags: -I${{includedir}} -I${{includedir}}/codec2\n",
                e.prefix
            ),
        )?;
        log::log("[extras] wrote codec2.pc");
    }
    if !pcdir.join("flite.pc").is_file() && libdir.join("libflite.a").is_file() {
        let mut flibs = String::new();
        for f in fsx::walk(&libdir) {
            let n = f.file_name().unwrap().to_string_lossy().to_string();
            if n.starts_with("libflite_") && n.ends_with(".a") {
                flibs.push_str(&format!(" -l{}", &n[3..n.len() - 2]));
            }
        }
        fsx::write(
            &pcdir.join("flite.pc"),
            &format!(
                "prefix={}\nlibdir=${{prefix}}/lib\nincludedir=${{prefix}}/include\nName: flite\nDescription: small text-to-speech engine\nVersion: 2.2\nLibs: -L${{libdir}}{flibs} -lflite\nLibs.private: -lm\nCflags: -I${{includedir}}/flite\n",
                e.prefix
            ),
        )?;
        log::log(&format!("[extras] wrote flite.pc ({flibs})"));
    }

    // linux 全量撞名审计：改名手术落完之后跑，报告的才是旗标仍掩盖
    // 的世界（含 prefix↔系统归档对——audit 函数注释有机制与用法）/
    // linux full-collision audit: runs after every archive surgery so
    // it reports exactly what the flag still hides (including
    // prefix↔system pairs — mechanism & usage in audit_dup_defs)
    if e.os == sys::Os::Linux {
        audit_dup_defs(&libdir, &e.work);
    }

    // windows 的重活（Requires.private 补齐、.pc 系统库修补、impshim、
    // rust_eh_personality、librsvg 自检）就是本道工序的一部分——在
    // postfix-run 子进程里跑输出才进得了 postfix.log；留在
    // extras_stage 尾部外置调用只落 CI 控制台，日志包里永远缺席
    // the heavyweight Windows pass (Requires.private top-up, .pc
    // system-lib patches, impshim, rust_eh_personality, librsvg
    // self-check) is part of this very pass — only inside the
    // postfix-run subprocess does its output land in postfix.log; called
    // separately at the tail of extras_stage it only reaches the CI
    // console and is forever absent from the log bundle
    if e.os == sys::Os::Windows {
        crate::platforms::windows_deps::fixup()?;
    }

    // 最后一道把关：合并所有重复键行（fixup 刚补的 Requires.private
    // 也在归一范围内）/ last word on .pc health: merge any repeated
    // keyword lines (including the Requires.private lines fixup just
    // appended)
    log::log("[extras] postfix: merging duplicated .pc key lines");
    pkgcfg::dedup_fields();
    log::log("[extras] postfix: done");
    Ok(())
}

/// nm 里是否有未定义引用（U 行）/ whether nm output has an undefined
/// reference (U line)
fn nm_undef(lib: &Path, sym: &str, dir: &Path) -> bool {
    sys::capture("nm", &[&lib.to_string_lossy()], dir)
        .unwrap_or_default()
        .lines()
        .any(|l| {
            let mut it = l.split_whitespace();
            it.next() == Some("U") && it.next() == Some(sym)
                || l.trim() == format!("U {sym}")
                || l.trim() == format!("U _{sym}")
        })
}

#[cfg(test)]
mod tests {
    use super::{Recipe, disabled_by_intent};
    use std::collections::HashMap;

    /// 测试配方构造：只需 name/flags 两栏，其余填空 / test recipe
    /// builder: only name and flags matter here, the rest stays empty
    fn rec(name: &'static str, flags: &'static str) -> Recipe {
        Recipe {
            name,
            targets: "all",
            check: "-",
            flags,
            run: |_| Ok(()),
            src: "",
        }
    }

    /// intent 映射构造 / intent-map builder
    fn intent(pairs: &[(&str, bool)]) -> Option<HashMap<String, bool>> {
        Some(pairs.iter().map(|(n, v)| (n.to_string(), *v)).collect())
    }

    /// disable 联动判定矩阵 / the skip-on-disable verdict matrix
    #[test]
    fn skip_on_disable_matrix() {
        // flags "-" 基础设施永不跳过 / "-" infrastructure never skips
        assert!(disabled_by_intent(&rec("freetype", "-"), &intent(&[])).is_none());
        // 特性 enable → 不跳 / enabled feature -> no skip
        assert!(
            disabled_by_intent(
                &rec("x264", "--enable-libx264"),
                &intent(&[("libx264", true)])
            )
            .is_none()
        );
        // 特性 disable → 跳 / disabled feature -> skip
        assert!(
            disabled_by_intent(
                &rec("x264", "--enable-libx264"),
                &intent(&[("libx264", false)])
            )
            .is_some()
        );
        // 未声明 = 默认关 → 跳 / undeclared = default off -> skip
        assert!(disabled_by_intent(&rec("x264", "--enable-libx264"), &intent(&[])).is_some());
        // 多旗标有一活口 → 不跳 / one survivor among several flags -> no skip
        assert!(
            disabled_by_intent(
                &rec("multi", "--enable-libx264 --enable-libx265"),
                &intent(&[("libx264", false), ("libx265", true)])
            )
            .is_none()
        );
        // FEATURES 表外名（笔误）→ 不跳 / names outside FEATURES (typos) -> no skip
        assert!(disabled_by_intent(&rec("typo", "--enable-nosuchfeature"), &intent(&[])).is_none());
        // intent None（yaml 炸）→ 不跳 / intent None (yaml broken) -> no skip
        assert!(disabled_by_intent(&rec("x264", "--enable-libx264"), &None).is_none());
    }
}

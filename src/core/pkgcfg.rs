//! pkg-config 查询与 .pc 文件修补
//! pkg-config queries and .pc patching

use crate::fsx;
use crate::sys;
use std::path::{Path, PathBuf};

/// pkg-config 查询统一入口 / single entry point for pkg-config invocations
pub fn pc(args: &[&str]) -> Result<String, String> {
    sys::capture("pkg-config", args, &sys::env().work)
}

/// pkg-config --exists <mod> / pkg-config --exists <mod>
pub fn exists(name: &str) -> bool {
    pc(&["--exists", name]).is_ok()
}

/// pkg-config --modversion / pkg-config --modversion
pub fn modversion(name: &str) -> String {
    pc(&["--modversion", name])
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// pkg-config --libs / pkg-config --libs
pub fn libs(name: &str) -> String {
    pc(&["--libs", name]).unwrap_or_default().trim().to_string()
}

/// pkg-config --libs --static / pkg-config --libs --static
pub fn libs_static(name: &str) -> Result<String, String> {
    pc(&["--libs", "--static", name])
}

/// pkg-config --variable=<v> / pkg-config --variable=<v>
pub fn variable(name: &str, var: &str) -> String {
    pc(&[&format!("--variable={var}"), name])
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// 单个验收记号：pkg-config 模块 | file:<前缀内路径> | hdrsym:<头@符号> |
/// arsym:<归档@符号> | "-" | "always"
/// One acceptance token: pkg-config module | file:<path under prefix> |
/// hdrsym:<header@symbol> | arsym:<archive@symbol> | "-" | "always"
pub fn check_token(c: &str) -> Result<(), String> {
    let e = sys::env();
    if c == "-" || c == "always" {
        return Ok(());
    }
    if let Some(rel) = c.strip_prefix("file:") {
        if e.prefix_win.join(rel).exists() {
            return Ok(());
        }
        return Err(format!("check: missing {}/{rel}", e.prefix));
    }
    if let Some(h) = c.strip_prefix("hdrsym:") {
        let (hdr, sym) = h.split_once('@').ok_or("bad hdrsym spec")?;
        if fsx::contains(&e.prefix_win.join("include").join(hdr), sym) {
            return Ok(());
        }
        return Err(format!("check: {sym} not found in {hdr}"));
    }
    if let Some(a) = c.strip_prefix("arsym:") {
        let (ar_path, sym) = a.split_once('@').ok_or("bad arsym spec")?;
        if crate::ar::has_sym(&e.prefix_win.join(ar_path), sym, &e.work) {
            return Ok(());
        }
        return Err(format!("check: {sym} not defined in {ar_path}"));
    }
    if exists(c) {
        Ok(())
    } else {
        Err(format!("check: pkg-config --exists {c} failed"))
    }
}

/// 逗号分隔验收表：全部记号过才算过 / comma-separated spec — all tokens
/// must pass
pub fn check_spec(spec: &str) -> Result<(), String> {
    for c in spec.split(',') {
        check_token(c.trim())?;
    }
    Ok(())
}

/// pc 文件路径：<prefix>/lib/pkgconfig/<name>.pc（POSIX 前缀转 Windows）
/// Path of a .pc file inside the prefix
pub fn pc_file(name: &str) -> PathBuf {
    sys::env()
        .prefix_win
        .join("lib")
        .join("pkgconfig")
        .join(format!("{name}.pc"))
}

/// pc_token_present：<file> 按空白拆词后是否含精确 token
/// Exact-token check against a file's whitespace-split words
pub fn token_present(file: &Path, token: &str) -> bool {
    fsx::read(file).split_whitespace().any(|t| t == token)
}

/// 往 .pc 的某个键行追加 token（无键则新建行；精确去重）
/// Append tokens to a .pc key line (creates the line when absent, dedups)
fn append_key(name: &str, key: &str, tokens: &[&str]) {
    let f = pc_file(name);
    if !f.is_file() {
        return;
    }
    let mut c = fsx::read(&f);
    for t in tokens {
        if token_present(&f, t) {
            continue;
        }
        let line = format!("{key}:");
        if let Some(pos) = c.find(&line) {
            let end = c[pos..].find('\n').map(|i| pos + i).unwrap_or(c.len());
            c.insert_str(end, &format!(" {t}"));
        } else {
            if !c.ends_with('\n') {
                c.push('\n');
            }
            c.push_str(&format!("{key}: {t}\n"));
        }
        crate::log::log(&format!(
            "patched {}: added {}",
            f.file_name().unwrap().to_string_lossy(),
            t
        ));
    }
    let _ = std::fs::write(&f, c);
}

/// pc_libs_private <name> <lib...> → Libs.private 追加
/// Append -l flags to Libs.private
pub fn libs_private(name: &str, libs: &[&str]) {
    append_key(name, "Libs.private", libs);
}

/// 裸归档路径改写：meson 把 find_library 解析到的静态库以全路径裸词
/// 写进 .pc（如 /prefix/lib/libglslang.a）。ffmpeg configure 把非 -l
/// 词当 flag 前置到扫描序列头部，静态库扫描顺序就此打碎——libplacebo
/// 在 linux 丢包的实证：glslang 系列裸路径全部被 hoist 到 -lplacebo
/// 之前，扫描到 libplacebo 时 glslang 符号再无人应答。此外裸搜的
/// opportunistic 检测还会把系统路径（/usr/lib/... 的 SPIRV-Tools）拖进
/// 闭合——既污染又错版本。本函数改写 Libs/Libs.private 两行：前缀内
/// （含 ${libdir} 形）裸路径转 -l 形且保留原序（扫描序正确性由此而来
/// ），前缀外裸路径直接删除——静态闭合按设计不允许引用系统库 / rewrite
/// bare archive paths: meson writes file-resolved static libs into the
/// .pc as bare full paths (e.g. /prefix/lib/libglslang.a). ffmpeg's
/// configure treats non--l tokens as flags and hoists them ahead of the
/// scan sequence, shattering static link order — the linux libplacebo
/// drop proved it: every bare glslang path landed before -lplacebo, so
/// by the time libplacebo was scanned nothing was left to answer its
/// glslang symbols. Worse, opportunistic detection drags system paths
/// (/usr/lib SPIRV-Tools) into the closure — contamination and version
/// skew at once. This rewrites the Libs/Libs.private lines: bare paths
/// inside the prefix (including ${libdir} form) become -l form with
/// their original order preserved (scan-order correctness comes from
/// that), bare paths outside the prefix are deleted outright — the
/// static closure must never reference system libraries by design
pub fn rewrite_bare_archives(name: &str) {
    let f = pc_file(name);
    if !f.is_file() {
        return;
    }
    let e = sys::env();
    // 前缀 lib 目录的两种拼写：原生路径（linux/mac 同形）与 meson 的
    // ${libdir} 变量形 / the two spellings of the prefix lib dir: the
    // native path (same shape on linux/mac) and meson's ${libdir} form
    let libdir = e
        .prefix_win
        .join("lib")
        .to_string_lossy()
        .replace('\\', "/");
    let c = fsx::read(&f);
    let mut out = String::with_capacity(c.len());
    let mut rewritten = 0usize;
    let mut dropped = 0usize;
    for line in c.lines() {
        if !line.starts_with("Libs") {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let mut tokens: Vec<&str> = line.split_whitespace().collect();
        let mut newl: Vec<String> = Vec::with_capacity(tokens.len());
        for t in tokens.drain(..) {
            // 裸归档词：含 /lib 且以 .a 结尾、非 - 开头 / a bare archive
            // token: contains /lib, ends in .a, no leading dash
            let bare = t.ends_with(".a") && !t.starts_with('-') && t.contains("/lib");
            if !bare {
                newl.push(t.to_string());
                continue;
            }
            let ours = t.starts_with(&libdir) || t.starts_with("${libdir}");
            if !ours {
                dropped += 1;
                continue;
            }
            let base = t.rsplit('/').next().unwrap_or(t);
            // libSPIRV.a → SPIRV：先剥 lib 前缀再剥 .a 后缀（bare 过
            // 滤已保证后缀存在）/ libSPIRV.a → SPIRV: strip the lib
            // prefix, then the .a suffix (the bare filter already
            // guarantees the suffix)
            let stem = base.strip_prefix("lib").unwrap_or(base);
            let stem = stem.strip_suffix(".a").unwrap_or(stem);
            newl.push(format!("-l{stem}"));
            rewritten += 1;
        }
        out.push_str(&newl.join(" "));
        out.push('\n');
    }
    if rewritten + dropped > 0 {
        let _ = std::fs::write(&f, out);
        crate::log::log(&format!(
            "rewrote {}: {rewritten} bare archives to -l form, dropped {dropped} system paths",
            f.file_name().unwrap().to_string_lossy()
        ));
    }
}

/// pc_cflags_private <name> <flag...> → Cflags.private 追加
/// Append -D flags to Cflags.private
pub fn cflags_private(name: &str, flags: &[&str]) {
    append_key(name, "Cflags.private", flags);
}

/// pc_requires_private <name> <req...> → Requires.private 追加
/// Append package names to Requires.private
pub fn requires_private(name: &str, reqs: &[&str]) {
    append_key(name, "Requires.private", reqs);
}

/// pc_require：依赖真装上了才往 Requires.private 追加
/// Append to Requires.private only when the dep is actually installed
pub fn require(name: &str, deps: &[&str]) {
    let f = pc_file(name);
    if !f.is_file() {
        return;
    }
    let avail: Vec<&str> = deps
        .iter()
        .copied()
        .filter(|d| !token_present(&f, d) && exists(d))
        .collect();
    requires_private(name, &avail);
}

/// pc_dedup_fields：合并 .pc 里重复的 "Key: value" 键行（pkg-config 0.29.2
/// 对重复字段 exit(1)）/ merge duplicated keyword lines in every .pc
/// (pkg-config 0.29.2 exits(1) on a repeated field)
pub fn dedup_fields() {
    let dir = sys::env().prefix_win.join("lib").join("pkgconfig");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    for e in rd.flatten() {
        let f = e.path();
        if f.extension().map(|x| x == "pc").unwrap_or(false) {
            dedup_one(&f);
        }
    }
}

/// 取参旗标清单：这些旗标吃掉后一个独立 token 作参数，去重/并入时
/// 必须"旗标+参数"整体行动——把旗标当裸 token 去重会把配对打散
/// （-framework A -framework B → -framework A B，clang 将 B 当输入文件
/// 报 no such file or directory）
/// Flags that consume the following standalone token as their argument —
/// dedup/merge must move them as flag+argument pairs; deduping the flag
/// itself as a bare token breaks the pairing (-framework A -framework B
/// becomes -framework A B and clang reports B as a missing input file)
const PAIR_FLAGS: &[&str] = &[
    "-framework",
    "-weak_framework",
    "-iframework",
    "-F",
    "-isystem",
    "-idirafter",
    "-iquote",
    "-imacros",
    "-include",
    "-isysroot",
    "-iprefix",
    "-iwithprefix",
    "-iwithprefixbefore",
    "-I",
    "-L",
    "-D",
    "-U",
    "-l",
    "-u",
    "-x",
    "-B",
    "-o",
    "-Xlinker",
    "-Xpreprocessor",
    "-Xassembler",
    "-Xclang",
];

/// Requires/Conflicts 关系符 / version operators used by Requires/Conflicts
const REQ_OPS: &[&str] = &["=", "<", ">", "<=", ">=", "!="];

/// 把键行值切成语义单元：取参旗标连参数一个单元；Requires* 键按
/// "mod op ver" 三元组；其余 token 各自成单元
/// Split a key-line value into semantic units: argument-taking flags pair
/// with their argument; Requires* keys form "mod op ver" triples; every
/// other token is its own unit
fn units_for(key: &str, line: &str) -> Vec<String> {
    let val = match line.find(':') {
        Some(i) => &line[i + 1..],
        None => line,
    };
    let toks: Vec<&str> = val.split_whitespace().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    let req = key.starts_with("Requires") || key == "Conflicts";
    while i < toks.len() {
        if req && i + 2 < toks.len() && REQ_OPS.contains(&toks[i + 1]) {
            // "mod op ver" 三元组整体成单元 / keep "mod op ver" triples whole
            out.push(format!("{} {} {}", toks[i], toks[i + 1], toks[i + 2]));
            i += 3;
        } else if PAIR_FLAGS.contains(&toks[i]) && i + 1 < toks.len() {
            // 旗标+参数一个单元 / flag + its argument as one unit
            out.push(format!("{} {}", toks[i], toks[i + 1]));
            i += 2;
        } else {
            out.push(toks[i].to_string());
            i += 1;
        }
    }
    out
}

/// 周期折叠：旧版 dedup_one 的污染产物是"整个值重复 k 遍"
/// （Name: aom aom、Libs.private: -framework A -framework B -framework A
/// -framework B），找值 token 序列的最小周期保留一期即治愈；健康的
/// "-framework A -framework B" 不是周期的，原样保留
/// Collapse repetition periods: the old dedup_one's damage is always
/// "whole value repeated k times" (Name: aom aom, Libs.private:
/// -framework A -framework B -framework A -framework B) — find the
/// smallest period of the value token sequence and keep one period;
/// a healthy "-framework A -framework B" is not periodic and stays
/// untouched
fn collapse_repeats(line: &str) -> String {
    let (head, val) = match line.find(':') {
        Some(i) => (&line[..=i], line[i + 1..].trim()),
        None => ("", line),
    };
    let toks: Vec<&str> = val.split_whitespace().collect();
    for p in 1..=toks.len() / 2 {
        if toks.len().is_multiple_of(p) && toks.iter().enumerate().all(|(i, t)| *t == toks[i % p]) {
            return format!(
                "{}{}{}",
                head,
                if head.is_empty() { "" } else { " " },
                toks[..p].join(" ")
            );
        }
    }
    line.to_string()
}

/// 逆修被打散的 -framework 配对：-framework 只取一个参数，其后跟裸
/// 单词（不是路径/变量/旗标）的，全是丢了旗标的框架名，各自补回
/// "-framework "——上轮 token 级去重把 "-framework A -framework B"
/// 压成 "-framework A B"，前缀里已存在的这种行据此原路复原
/// Re-pair split -framework sequences: -framework takes exactly one
/// argument; bare words (not paths/vars/flags) following its argument
/// are framework names that lost their flag — give each its own
/// "-framework ". The previous token-level dedup collapsed
/// "-framework A -framework B" into "-framework A B"; this restores
/// such lines already in prefixes
fn repair_frameworks(line: &str) -> String {
    let toks: Vec<&str> = line.split_whitespace().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        out.push(t.to_string());
        i += 1;
        if t == "-framework" && i < toks.len() {
            // 正式参数 / the real argument
            out.push(toks[i].to_string());
            i += 1;
            // 后续裸词补回旗标 / bare following words get their flag back
            while i < toks.len()
                && toks[i]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                out.push(format!("-framework {}", toks[i]));
                i += 1;
            }
        }
    }
    out.join(" ")
}

/// 剥掉错贴到绝对路径上的 -l 前缀：上游（SDL 的 listtostr 是实证）把
/// find_library 的全路径结果混进待加 -l 的清单，产出
/// "-l/opt/.../libXext.a" 这种 ld 永远解不开的记号；绝对路径本身
/// 就是合法的链接输入，剥前缀即复原。只动 "-l/" 开头的 token：
/// "-l:libX.a" 精确名形式与 -lm 裸名都不受影响 / Strip an -l prefix
/// wrongly pasted onto an absolute path: upstreams (SDL's listtostr,
/// empirical) mix find_library's full-path results into the
/// to-be-"-l"-prefixed list, producing "-l/opt/.../libXext.a" tokens
/// ld can never resolve; the absolute path itself is already a valid
/// link input, so dropping the prefix restores it. Only touches
/// tokens starting "-l/": the "-l:libX.a" exact-name form and bare
/// names like -lm are unaffected
fn repair_lflag_path(line: &str) -> String {
    if !line.contains("-l/") {
        return line.to_string();
    }
    line.split_whitespace()
        .map(|t| match t.strip_prefix("-l/") {
            Some(rest) if !rest.is_empty() => format!("/{rest}"),
            _ => t.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 发射前治愈键行：先周期折叠（旧 bug 的翻倍值），再 -l+绝对路径
/// 剥前缀（上游 find_library 全路径混入 -l 清单的畸形），接着
/// -framework 复原（token 级去重的断配对），最后剥 -R rpath 记号
/// （上游 libtool/gnulib rpath 泄漏——zvbi 0.2.47 实证；这条链是
/// extras 配方产出 .pc 的公共关口，linux/macOS 的源码构建 zvbi
/// 由此获得与 windows pacman 层相同的免疫）；四阶段幂等，健康行
/// 原样通过 / Heal a key line before emit: repetition collapse first
/// (the old bug's doubled values), then -l+absolute-path prefix
/// stripping (upstream malformed output mixing find_library full
/// paths into the -l list), then -framework re-pairing (the
/// token-level dedup's broken pairings), finally -R rpath token
/// stripping (upstream libtool/gnulib rpath leakage — zvbi 0.2.47
/// observed; this chain is the shared gate every recipe-produced .pc
/// passes through, so linux/macOS source-built zvbi gains the same
/// immunity as the windows pacman layer); all idempotent, healthy
/// lines pass through
fn heal_key_line(line: &str) -> String {
    let r = repair_lflag_path(&collapse_repeats(line));
    let r = if r.contains("-framework") {
        repair_frameworks(&r)
    } else {
        r
    };
    strip_rpath_flags(&r)
}

/// 单文件键行合并（值拼到首次出现处；k=v 变量行不动）
/// Merge duplicate keyword lines of one file (values fold into first
/// occurrence; k=v variable lines untouched)
fn dedup_one(f: &Path) {
    let c = fsx::read(f);
    let mut seen: std::collections::HashMap<String, usize> = Default::default();
    let mut lines: Vec<String> = Vec::new();
    let mut order: Vec<usize> = Vec::new();
    for line in c.lines() {
        let is_key = line
            .chars()
            .next()
            .map(|ch| ch.is_ascii_alphabetic())
            .unwrap_or(false)
            && line[..line.find(':').unwrap_or(line.len())]
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '.')
            && line.contains(':')
            && !line.starts_with(char::is_whitespace);
        let has_eq_before_colon = line
            .find('=')
            .map(|i| i < line.find(':').unwrap_or(usize::MAX))
            .unwrap_or(false);
        if is_key && !has_eq_before_colon {
            let key = &line[..line.find(':').unwrap()];
            if let Some(&first) = seen.get(key) {
                // 按语义单元并入首现行——Libs/Cflags 走旗标+参数对，
                // Requires 走 "mod op ver" 三元组；裸 token 并入会把
                // "-framework B" 拆成挂空旗标、把 ">= 2.0" 的版本约束
                // 丢掉 / fold into the first occurrence in semantic
                // units — flag+argument pairs for Libs/Cflags,
                // "mod op ver" triples for Requires; bare-token merging
                // would strand -framework arguments and drop version
                // constraints like ">= 2.0"
                let mut have = units_for(key, &lines[first]);
                // 并入前先治愈 dup 行——否则 "-framework B C" 里的裸 C
                // 会脱离旗标被并入 / heal the dup line before merging —
                // otherwise a bare C in "-framework B C" would merge in
                // stranded from its flag
                for u in units_for(key, &heal_key_line(line)) {
                    if !have.contains(&u) {
                        have.push(u.clone());
                        lines[first].push(' ');
                        lines[first].push_str(&u);
                    }
                }
                continue;
            }
            seen.insert(key.to_string(), lines.len());
            // 注意：这里不能再 order.push——首现行由下面共用的
            // order.push+lines.push 发射，双推会让每个首现键行输出两份
            // （旧实现正是这样把 .pc 越"修"越重复）/ do NOT order.push
            // here — the first-seen line is emitted by the shared
            // order.push+lines.push below; a double push prints every
            // first key line twice (the old implementation kept making
            // .pc files *more* duplicated this way)
        }
        order.push(lines.len());
        lines.push(if is_key && !has_eq_before_colon {
            heal_key_line(line)
        } else {
            line.to_string()
        });
    }
    let out: Vec<&str> = order.iter().map(|&i| lines[i].as_str()).collect();
    if out.join("\n") + "\n" != c {
        let _ = std::fs::write(f, out.join("\n") + "\n");
        crate::log::log(&format!(
            "[extras] merged duplicate key lines in {}",
            f.file_name().unwrap().to_string_lossy()
        ));
    }
}

/// pc_sanitize_requires <pcfile>：丢掉解析不到 .pc 的 Requires 记号，
/// 其归档在时的按 -l 形式补进 Libs.private
/// Drop Requires tokens that resolve to no .pc; dropped tokens whose archive
/// exists are re-emitted as -l flags in Libs.private
pub fn sanitize_requires(f: &Path) {
    if !f.is_file() {
        return;
    }
    let mut c = fsx::read(f);
    for key in ["Requires.private", "Requires"] {
        let Some(pos) = c.find(&format!("{key}:")) else {
            continue;
        };
        let end = c[pos..].find('\n').map(|i| pos + i).unwrap_or(c.len());
        let mods = c[pos + key.len() + 1..end].trim().to_string();
        if mods.is_empty() {
            continue;
        }
        // 全行可解析就跳过 / skip when the whole line resolves
        if exists(&mods) {
            continue;
        }
        let (mut keep, mut add) = (String::new(), String::new());
        let mut prev_op = false;
        for m in mods.split_whitespace() {
            if ["=", "<", ">", "<=", ">=", "!="].contains(&m) {
                prev_op = true;
                continue;
            }
            if prev_op {
                prev_op = false;
                continue;
            }
            if exists(m) {
                keep.push(' ');
                keep.push_str(m);
                continue;
            }
            for cand in [
                m.to_string(),
                m.split('-').next().unwrap_or(m).to_string(),
                m.trim_start_matches("lib").to_string(),
            ] {
                if sys::env()
                    .prefix_win
                    .join("lib")
                    .join(format!("lib{cand}.a"))
                    .is_file()
                {
                    add.push_str(&format!(" -l{cand}"));
                    break;
                }
            }
            crate::log::log(&format!(
                "[extras] pc_sanitize: {}: dropped unresolved requires '{m}'",
                f.file_name().unwrap().to_string_lossy()
            ));
        }
        let keep = keep.trim().to_string();
        let new_line = if keep.is_empty() {
            String::new()
        } else {
            format!("{key}: {keep}")
        };
        c.replace_range(pos..end, &new_line);
        if !add.is_empty() {
            let name = f.file_stem().unwrap().to_string_lossy().to_string();
            let _ = std::fs::write(f, &c);
            libs_private(&name, &[add.trim()]);
            c = fsx::read(f);
        }
    }
    let _ = std::fs::write(f, c);
}

/// pc_heal_req_ops <content>：愈合 Requires/Requires.private/Conflicts
/// 行里被剥掉运算符的 `mod ver` 裸对——补回 `>=`。旧版补丁器（Rust
/// 移植前的 sed 时代）曾把 `gobject-2.0 >= 2.56.0` 修成
/// `gobject-2.0 2.56.0`，裸版本 `2.56.0` 随后被 pkg-config 当成
/// 不存在的伪包（"Package '2.56.0', required by 'gdk-pixbuf-2.0',
/// not found"）；坏 .pc 随 deps 快照/环境缓存无限续命，pacman
/// --needed 又不会重写已装文件。msys2 的 Requires 约束一律是 `>=`
/// 写法，恢复是安全的；幂等，健康行原样通过
/// Reinsert `>=` into bare `mod ver` pairs inside
/// Requires/Requires.private/Conflicts lines whose operator was
/// stripped. A pre-Rust sed-era patcher rewrote
/// `gobject-2.0 >= 2.56.0` as `gobject-2.0 2.56.0`, leaving the bare
/// `2.56.0` to be read by pkg-config as a phantom package
/// ("Package '2.56.0', required by 'gdk-pixbuf-2.0', not found"); the
/// damaged .pc files ride the deps snapshot/env cache forever and
/// `pacman --needed` never rewrites installed files. msys2 Requires
/// constraints are uniformly `>=`, so restoring is safe; idempotent,
/// healthy lines pass through unchanged
pub fn heal_req_ops(c: &str) -> String {
    let mut out = String::with_capacity(c.len() + 16);
    for line in c.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        let (key, val) = match body.split_once(':') {
            Some((k, v)) => (k.trim(), v),
            None => {
                out.push_str(line);
                continue;
            }
        };
        if !matches!(key, "Requires" | "Requires.private" | "Conflicts") {
            out.push_str(line);
            continue;
        }
        let toks: Vec<&str> = val.split_whitespace().collect();
        let mut parts: Vec<&str> = Vec::with_capacity(toks.len() + 2);
        // 前一记号是普通模块名时，紧跟的裸版本说明运算符被剥了 /
        // a bare version right after a plain module name means the
        // operator between them was stripped
        let mut prev_was_name = false;
        for t in toks {
            let core = t.trim_end_matches(',');
            let bare_ver = !core.is_empty()
                && core.chars().next().unwrap().is_ascii_digit()
                && core.chars().all(|ch| ch.is_ascii_digit() || ch == '.');
            let is_op = REQ_OPS.contains(&t);
            if bare_ver && prev_was_name {
                parts.push(">=");
            }
            parts.push(t);
            prev_was_name = !is_op && !bare_ver;
        }
        out.push_str(key);
        out.push(':');
        if !parts.is_empty() {
            out.push(' ');
            out.push_str(&parts.join(" "));
        }
        out.push_str(nl);
    }
    out
}

/// pc_strip_rpath_flags <content>：剥掉 Libs*/Cflags* 键行里的 `-R`
/// rpath 记号。实证人祸：MSYS2 zvbi 0.2.47（沉睡十余年后的上游新
/// 版）的 zvbi-0.2.pc 把 libtool 漏出的 `-R/ucrt64/lib` 直接写进
/// Libs——`-R` 是 Solaris 式 rpath 写法，GNU ld 的 `-R` 却是"从文件
/// 读符号"之意，gcc 驱动更是直接拒绝（`unrecognized command-line
/// option '-R'`），ffmpeg configure 的 zvbi 探测随之暴毙、零退化
/// 防线终止整个构建。Windows 链接本无 rpath 概念，这类记号在任何
/// .pc 里都是纯泄漏，剥除永远安全。匹配必须精确：只剥独立 `-R`
/// （连吞其后紧随的路径参数——libtool 分离写法）与胶合形 `-R/`、
/// `-R${`；clang 的 `-Rpass=` 系列优化备注旗标同样以 `-R` 开头，
/// 误剥会伤及合法 Cflags。幂等，健康行原样通过
/// Strip `-R` rpath tokens out of Libs*/Cflags* key lines. Empirical
/// damage: MSYS2 zvbi 0.2.47 (the upstream's first release in over a
/// decade) ships a zvbi-0.2.pc whose Libs carries libtool-leaked
/// `-R/ucrt64/lib` — `-R` is the Solaris-style rpath spelling, GNU
/// ld's `-R` means "read symbols from file" instead, and the gcc
/// driver rejects it outright (`unrecognized command-line option
/// '-R'`), killing ffmpeg configure's zvbi probe and with it the
/// whole build at the zero-degradation gate. Windows linking has no
/// rpath concept at all, so such tokens are pure leakage in any .pc
/// and stripping is always safe. Matching must be precise: only a
/// standalone `-R` (swallowing the path argument right after it —
/// libtool's split spelling) and the glued forms `-R/`/`-R${` are
/// dropped; clang's `-Rpass=` optimization-remark flags start with
/// `-R` too and must survive. Idempotent, healthy lines pass through
/// unchanged
///
/// Params：
/// - c: &str，.pc 文件全文 / whole .pc file content
pub fn strip_rpath_flags(c: &str) -> String {
    let mut out = String::with_capacity(c.len());
    for line in c.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        let (key, val) = match body.split_once(':') {
            Some((k, v)) => (k.trim(), v),
            None => {
                out.push_str(line);
                continue;
            }
        };
        if !matches!(key, "Libs" | "Libs.private" | "Cflags" | "Cflags.private") {
            out.push_str(line);
            continue;
        }
        let toks: Vec<&str> = val.split_whitespace().collect();
        // 快速通道：无 `-R` 形记号时整行字节级原样，连空白都不重组 /
        // fast path: without any -R-shaped token the line passes through
        // byte-identical — not even the whitespace is regrouped
        let hit = toks
            .iter()
            .any(|t| *t == "-R" || t.starts_with("-R/") || t.starts_with("-R${"));
        if !hit {
            out.push_str(line);
            continue;
        }
        let mut parts: Vec<&str> = Vec::with_capacity(toks.len());
        let mut i = 0;
        while i < toks.len() {
            let t = toks[i];
            if t == "-R" {
                // 独立 -R：紧随其后的路径形 token 是它的参数，一并吞掉；
                // 后面若非路径（异常输入）则只丢旗标本身 / standalone
                // -R: the path-shaped token right after it is the
                // argument and drops with it; when what follows is not
                // a path (abnormal input) only the flag itself drops
                if i + 1 < toks.len()
                    && (toks[i + 1].starts_with('/') || toks[i + 1].starts_with("${"))
                {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if t.starts_with("-R/") || t.starts_with("-R${") {
                // 胶合形（-R/ucrt64/lib、-R${libdir}）整体丢弃 /
                // glued forms (-R/ucrt64/lib, -R${libdir}) drop outright
                i += 1;
                continue;
            }
            parts.push(t);
            i += 1;
        }
        out.push_str(key);
        out.push(':');
        if !parts.is_empty() {
            out.push(' ');
            out.push_str(&parts.join(" "));
        }
        out.push_str(nl);
    }
    out
}

/// extras_lto_free <archive>：归档无 GCC LTO 字节码标记
/// Reject archives carrying GCC LTO bytecode markers
pub fn lto_free(a: &Path) -> bool {
    match std::fs::read(a) {
        Ok(b) => {
            let n = b.len();
            let hay = &b[..n.min(b.len())];
            let has = |pat: &[u8]| -> bool { hay.windows(pat.len()).any(|w| w == pat) };
            // '.gnu.lto_' 段名与 '__gnu_lto_' 标记符号 / section + marker
            !has(b"gnu.lto_") && !has(b"gnu_lto")
        }
        Err(_) => true,
    }
}

/// extras_static_libs_ok <check>：每个 pkg-config 模块的每个 -l 旗标都
/// 必须解析到静态归档（前缀内还必须 LTO-free）
/// Every -l flag of every pkg-config module in <check> must resolve to a
/// static archive (LTO-free when inside the prefix)
pub fn static_libs_ok(check: &str) -> Result<(), String> {
    let e = sys::env();
    for c in check.split(',') {
        let c = c.trim();
        if c.is_empty()
            || c == "-"
            || c.starts_with("file:")
            || c.starts_with("hdrsym:")
            || c.starts_with("arsym:")
        {
            continue;
        }
        if !exists(c) {
            return Err(format!("pkg-config --exists {c} failed"));
        }
        let msys = if e.env_prefix.is_empty() {
            e.prefix.clone()
        } else {
            e.env_prefix.clone()
        };
        let mut libdirs = vec![
            variable(c, "libdir"),
            format!("{}/lib", e.env_prefix),
            format!("{}/lib64", e.env_prefix),
            format!("{msys}/lib"),
            format!("{msys}/x86_64-w64-mingw32/lib"),
            format!("{msys}/aarch64-w64-mingw32/lib"),
        ];
        let mut libs_line = libs(c);
        if !format!(" {libs_line} ").contains(" -l") {
            // 无 -l 记号时从 .pc 文本兜底 / .pc fallback when no -l tokens
            let pc = {
                let p = Path::new(&variable(c, "pcfiledir")).join(format!("{c}.pc"));
                if p.is_file() { p } else { pc_file(c) }
            };
            if pc.is_file() {
                libs_line = fsx::read(&pc)
                    .lines()
                    .filter(|l| l.starts_with("Libs"))
                    .map(|l| l.split(':').nth(1).unwrap_or("").to_string())
                    .collect::<Vec<_>>()
                    .join(" ");
            }
        }
        let mut probed = false;
        for tok in libs_line.split_whitespace() {
            if let Some(rest) = tok.strip_prefix("-L") {
                libdirs.push(rest.to_string());
                continue;
            }
            if !tok.starts_with("-l") {
                continue;
            }
            probed = true;
            let ar_name = if let Some(exact) = tok.strip_prefix("-l:") {
                exact.to_string()
            } else {
                format!("lib{}.a", &tok[2..])
            };
            let mut found = false;
            for d in &libdirs {
                let dw = sys::posix_to_win(d, &e.msys2_root);
                let cand = dw.join(&ar_name);
                if cand.is_file() {
                    if !d.starts_with(&e.env_prefix) || lto_free(&cand) {
                        found = true;
                        break;
                    }
                    crate::log::log(&format!(
                        "[extras] check: {ar_name} carries foreign LTO bytecode"
                    ));
                }
            }
            if !found {
                // 工具链搜索路径兜底——-print-file-name 是 joined 选项：
                // 拆成两参数传给 gcc/clang，驱动会把库名当成链接输入而
                // 非探测目标，必返空。windows_deps 的 libatomic 探测用的
                // 正是 joined 形式 / compiler search path fallback —
                // -print-file-name is a joined option: split into two
                // argv entries and the driver treats the name as a link
                // input rather than a probe target, always yielding
                // nothing; the libatomic probe in windows_deps uses the
                // joined form for exactly this reason
                let arg = format!("-print-file-name={ar_name}");
                let d = sys::capture(&e.cc, &[arg.as_str()], &e.work)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if !d.is_empty() && d != ar_name && Path::new(&d).is_file() {
                    found = true;
                }
            }
            if !found && e.os != sys::Os::Windows && links_system(tok) {
                found = true;
            }
            if !found {
                return Err(format!("{c} needs {tok} but no static archive resolves"));
            }
        }
        if !probed {
            return Err(format!("{c}: no -l token probed"));
        }
    }
    Ok(())
}

/// 系统库链接探针：-lm/-lc++/-lz/-ldl/-liconv 这类记号在 POSIX 上指向
/// OS 随带的 dylib/tbd（libSystem），永远不会有 .a 落在搜索路径里。
/// 空程序试链一次判断旗标是否在链接器默认路径上可解析——故意不带
/// .pc 的 -L：指向前缀的 -L 会让 .dylib 蒙混过关（那是运行时依赖而非
/// 静态输入），指向 brew 这类第三方前缀的 -L 同样不是系统库。
/// System-library link probe: tokens like -lm/-lc++/-lz/-ldl/-liconv name
/// OS-provided dylibs/tbd stubs (libSystem) that never ship a .a on the
/// search path. Link an empty program to decide whether the flag resolves
/// on the linker's default paths — deliberately WITHOUT the .pc's -L
/// dirs: a -L into the prefix would let a .dylib slip through (a runtime
/// dep, not a static input), and a -L into a third-party prefix like
/// Homebrew is not a system library either.
fn links_system(tok: &str) -> bool {
    let e = sys::env();
    let probe_c = e.work.join(".ffbuild-pkgprobe.c");
    let probe_o = e.work.join(".ffbuild-pkgprobe");
    if fsx::write(&probe_c, "int main(void){return 0;}\n").is_err() {
        return false;
    }
    let args = [
        "-x",
        "c",
        &probe_c.to_string_lossy(),
        "-o",
        &probe_o.to_string_lossy(),
        tok,
    ];
    let ok = sys::run(&e.cc, &args, &e.work).unwrap_or(1) == 0;
    let _ = std::fs::remove_file(&probe_o);
    ok
}

#[cfg(test)]
mod tests {
    //! strip_rpath_flags 单元测试：真实 MSYS2 zvbi 0.2.47 fixture、
    //! clang -Rpass 安全、幂等性 / unit tests for strip_rpath_flags:
    //! real MSYS2 zvbi 0.2.47 fixtures, clang -Rpass safety, idempotence
    use super::strip_rpath_flags;

    /// MSYS2 ucrt64 zvbi-0.2.47-1 的真实 Libs 行 / the real Libs line
    /// of MSYS2 ucrt64 zvbi-0.2.47-1
    const ZVBI_UCRT64: &str = "prefix=/ucrt64\nexec_prefix=${prefix}\nlibdir=${exec_prefix}/lib\nincludedir=${prefix}/include\n\nName: ZVBI \nDescription: VBI Capturing and Decoding Library\nRequires: \nVersion: 0.2.47\nLibs: -L${libdir} -lzvbi -lm  -lpthread -lm  -lws2_32 -L/ucrt64/lib -liconv -R/ucrt64/lib\nCflags: -I${includedir}\n";

    /// MSYS2 clangarm64 zvbi-0.2.47-1 的真实 Libs 行（两处 -R）/ the
    /// real Libs line of MSYS2 clangarm64 zvbi-0.2.47-1 (two -R tokens)
    const ZVBI_CLANGARM64: &str = "Libs: -L${libdir} -lzvbi -lm -L/clangarm64/lib -lintl -R/clangarm64/lib -ladvapi32 -lpthread -lm  -lws2_32 -L/clangarm64/lib -liconv -R/clangarm64/lib -lpng -lz\n";

    #[test]
    // 真实 fixture：胶合形 -R/ucrt64/lib 剥除，其余 token 全保 /
    // real fixture: the glued -R/ucrt64/lib drops, every other token survives
    fn strips_real_zvbi_ucrt64() {
        let out = strip_rpath_flags(ZVBI_UCRT64);
        assert!(
            !out.split_whitespace()
                .any(|t| t == "-R" || t.starts_with("-R/"))
        );
        let libs = out.lines().find(|l| l.starts_with("Libs:")).unwrap();
        for tok in [
            "-L${libdir}",
            "-lzvbi",
            "-lpthread",
            "-lws2_32",
            "-L/ucrt64/lib",
            "-liconv",
        ] {
            assert!(libs.split_whitespace().any(|t| t == tok), "lost {tok}");
        }
        // 非目标行字节级原样 / non-target lines stay byte-identical
        assert!(out.contains("Version: 0.2.47\n"));
        assert!(out.contains("Cflags: -I${includedir}\n"));
    }

    #[test]
    // 一行两处胶合 -R 全部剥除 / both glued -R tokens in one line drop
    fn strips_real_zvbi_clangarm64_twice() {
        let out = strip_rpath_flags(ZVBI_CLANGARM64);
        assert!(!out.contains("-R/clangarm64"));
        assert!(out.contains("-lintl") && out.contains("-lpng"));
    }

    #[test]
    // 分离写法：独立 -R 连吞紧随的路径参数 / split spelling: a
    // standalone -R swallows the path argument right after it
    fn strips_standalone_with_path() {
        let out = strip_rpath_flags("Libs: -lzvbi -R /ucrt64/lib -lm\n");
        assert_eq!(out, "Libs: -lzvbi -lm\n");
    }

    #[test]
    // 独立 -R 后非路径：只丢旗标本身（异常输入的保守处理）/
    // standalone -R before a non-path: only the flag itself drops
    fn strips_standalone_without_path() {
        let out = strip_rpath_flags("Libs: -lzvbi -R -lm\n");
        assert_eq!(out, "Libs: -lzvbi -lm\n");
    }

    #[test]
    // -R${libdir} 变量胶合形 / the -R${libdir} variable-glued form
    fn strips_variable_glued() {
        let out = strip_rpath_flags("Libs.private: -R${libdir} -liconv\n");
        assert_eq!(out, "Libs.private: -liconv\n");
    }

    #[test]
    // clang -Rpass 系列与 -R 开头的其他合法旗标不受影响 / clang's
    // -Rpass family and other legitimate -R-prefixed flags survive
    fn keeps_clang_remark_flags() {
        let input = "Cflags: -O2 -Rpass=inline -Rpass-analysis=licm -Rno-pass-inline -I/inc\n";
        assert_eq!(strip_rpath_flags(input), input);
    }

    #[test]
    // 幂等：二次剥除不再变化 / idempotent: a second pass changes nothing
    fn idempotent() {
        let once = strip_rpath_flags(ZVBI_UCRT64);
        assert_eq!(strip_rpath_flags(&once), once);
    }

    #[test]
    // 健康行字节级原样（空白不重组）/ healthy lines pass through
    // byte-identical (whitespace is not regrouped)
    fn healthy_untouched() {
        let input = "Libs:  -L/a  -lzvbi   -lm\n";
        assert_eq!(strip_rpath_flags(input), input);
    }

    #[test]
    // 非 Libs/Cflags 键行不动 / non-Libs/Cflags key lines untouched
    fn other_keys_untouched() {
        let input = "Requires: -R/ucrt64/lib\nName: -R\n";
        assert_eq!(strip_rpath_flags(input), input);
    }

    #[test]
    // 无尾换行的末行同样处理 / the final line without a trailing
    // newline is processed too
    fn no_trailing_newline() {
        let out = strip_rpath_flags("Libs: -lz -R/x");
        assert_eq!(out, "Libs: -lz");
    }
}

#[cfg(test)]
mod heal_line_tests {
    //! heal_key_line 集成链测试：-R 剥除经 extras 公共关口生效 /
    //! heal_key_line chain integration: -R stripping through the
    //! shared extras gate
    use super::heal_key_line;

    #[test]
    // 键行级集成：含 -R 的 Libs 行经公共链剥净 / line-level
    // integration: an -R-carrying Libs line comes out clean
    fn chain_strips_rpath() {
        assert_eq!(
            heal_key_line("Libs: -lzvbi -lm -R/ucrt64/lib"),
            "Libs: -lzvbi -lm"
        );
    }

    #[test]
    // 健康键行经链字节级原样 / a healthy key line passes the chain
    // byte-identical
    fn chain_healthy_untouched() {
        let l = "Libs:  -L/a   -lzvbi -lm";
        assert_eq!(heal_key_line(l), l);
    }
}

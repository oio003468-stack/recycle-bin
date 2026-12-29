//! 快速回收站扫描：直接读取 `<盘>:\$Recycle.Bin\<SID>` 目录。
//!
//! 关键点：
//! - 目录枚举用 `FindFirstFileW`，一次拿到 `$I` / `$R` 配对、类型、大小；
//!   `$I` 文件自身的时间戳就等于记录里的「删除时间」，无需读文件内容即可排序；
//! - 原文件名 / 原位置只在 `$I` 内容里，读取单独放到后台并行做（见 backend 的
//!   增量解析），并持久化到索引缓存，后续启动不再重复读几十万个小文件；
//! - 不经过 Shell COM 逐项枚举（几十万项时 Shell 枚举要几小时）。
//!
//! `$I` 记录格式（Vista+，version 2）：
//! - 0..8   头部（首字节为版本号 2）
//! - 8..16  原文件大小（u64，目录为 0）
//! - 16..24 删除时间（FILETIME，i64）
//! - 24..28 原路径字符数（u32，UTF-16 码元数）
//! - 28..   原完整路径（UTF-16LE），末尾带 0 终止符

use std::collections::HashMap;
use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::time::Instant;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const INVALID_HANDLE_VALUE: *mut c_void = !0usize as *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Win32FindDataW {
    pub(crate) dw_file_attributes: u32,
    ft_creation_time: [u32; 2],
    ft_last_access_time: [u32; 2],
    ft_last_write_time: [u32; 2],
    n_file_size_high: u32,
    n_file_size_low: u32,
    dw_reserved0: u32,
    dw_reserved1: u32,
    pub(crate) c_file_name: [u16; 260],
    c_alternate_file_name: [u16; 14],
}

impl Win32FindDataW {
    fn last_write_ft(&self) -> u64 {
        ((self.ft_last_write_time[1] as u64) << 32) | self.ft_last_write_time[0] as u64
    }
    fn last_write_unix(&self) -> i64 {
        filetime_to_unix(self.last_write_ft() as i64)
    }
    fn file_size(&self) -> u64 {
        ((self.n_file_size_high as u64) << 32) | self.n_file_size_low as u64
    }
}

const FINDEX_INFO_BASIC: u32 = 1;
const FINDEX_SEARCH_NAME_MATCH: u32 = 0;
const FIND_FIRST_EX_LARGE_FETCH: u32 = 2;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FindFirstFileW(file_name: *const u16, find_data: *mut Win32FindDataW) -> *mut c_void;
    fn FindFirstFileExW(
        file_name: *const u16,
        info_level: u32,
        find_data: *mut c_void,
        search_op: u32,
        search_filter: *mut c_void,
        flags: u32,
    ) -> *mut c_void;
    fn FindNextFileW(find_handle: *mut c_void, find_data: *mut Win32FindDataW) -> i32;
    fn FindClose(find_handle: *mut c_void) -> i32;
    fn GetLogicalDrives() -> u32;
    fn GetDriveTypeW(root_path_name: *const u16) -> u32;
    fn GetCurrentProcess() -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        class: u32,
        info: *mut c_void,
        len: u32,
        ret_len: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> i32;
}

/// 枚举阶段得到的一个回收站条目（还没读 `$I` 内容）
pub struct RawEntry {
    /// `$R` 数据文件的完整路径（也是 trash2 的 item id）
    pub id: String,
    /// `$I` 记录文件名（如 `$IABC123.txt`，不含目录；只有要解析的新条目才拼完整路径）
    pub i_name: String,
    pub is_dir: bool,
    /// `$R` 数据文件大小（文件有效；目录为 0）
    pub size: u64,
    /// 删除时间（Unix 秒，来自 `$I` 文件时间戳，与记录内容一致）
    pub deleted_unix: i64,
}

impl RawEntry {
    /// `$I` 记录文件完整路径（由 `$R` 路径的目录部分 + `$I` 文件名拼出，按需生成）
    pub fn i_path(&self) -> String {
        match self.id.rfind('\\') {
            Some(p) => {
                let mut s = String::with_capacity(p + 1 + self.i_name.len());
                s.push_str(&self.id[..p + 1]);
                s.push_str(&self.i_name);
                s
            }
            None => self.i_name.clone(),
        }
    }
}

/// 把 UTF-16 后缀转成小写折叠后的 FNV-1a 哈希（不分配字符串）
#[inline]
pub(crate) fn suffix_hash(units: &[u16]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &u in units {
        let c: u32 = if u < 128 {
            (u as u8).to_ascii_lowercase() as u32
        } else {
            0x100 + u as u32
        };
        h ^= c as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 解析 `$I` 内容得到的元数据
pub struct ParsedMeta {
    pub name: String,
    pub parent: String,
    pub time_deleted: i64,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn trace_on() -> bool {
    std::env::var_os("RECYCLEBIN_TRACE").is_some()
}

/// 给绝对路径加上 `\\?\` 前缀，绕过 260 字符路径限制
pub fn verbatim(p: &OsStr) -> OsString {
    let s = p.to_string_lossy();
    if s.starts_with(r"\\?\") {
        p.to_os_string()
    } else if s.len() >= 2 && s.as_bytes()[1] == b':' {
        let mut out = OsString::from(r"\\?\");
        out.push(p);
        out
    } else {
        p.to_os_string()
    }
}

fn filetime_to_unix(ft: i64) -> i64 {
    const EPOCH_DIFF: i64 = 116_444_736_000_000_000;
    let n = ft - EPOCH_DIFF;
    if n <= 0 { 0 } else { n / 10_000_000 }
}

fn current_user_sid() -> Option<String> {
    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        _attrs: u32,
    }
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    unsafe {
        let mut token: *mut c_void = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut len: u32 = 0;
        GetTokenInformation(token, TOKEN_USER_CLASS, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            CloseHandle(token);
            return None;
        }
        // 用 u64 缓冲保证指针对齐
        let mut buf: Vec<u64> = vec![0u64; (len as usize).div_ceil(8)];
        let ok = GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            buf.as_mut_ptr() as *mut c_void,
            len,
            &mut len,
        );
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let saa = &*(buf.as_ptr() as *const SidAndAttributes);
        let mut sptr: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(saa.sid, &mut sptr) == 0 || sptr.is_null() {
            return None;
        }
        let mut n = 0usize;
        while *sptr.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(sptr, n));
        LocalFree(sptr as *mut c_void);
        Some(s)
    }
}

fn fixed_drives() -> Vec<char> {
    let mut out = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u8 {
        if mask & (1u32 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i) as char;
        let root = format!("{letter}:\\");
        let w = wide(&root);
        let ty = unsafe { GetDriveTypeW(w.as_ptr()) };
        // DRIVE_REMOVABLE = 2, DRIVE_FIXED = 3
        if ty == 2 || ty == 3 {
            out.push(letter);
        }
    }
    out
}

/// 解析 `$I` 记录内容，返回（原完整路径, 删除时间 FILETIME）
fn parse_record(data: &[u8]) -> Option<(String, i64)> {
    if data.len() < 26 {
        return None;
    }
    let version = data[0];
    let ft = i64::from_le_bytes(data.get(16..24)?.try_into().ok()?);
    let (start, max_units) = if version >= 2 {
        let n = u32::from_le_bytes(data.get(24..28)?.try_into().ok()?) as usize;
        (28usize, n.min(data.len().saturating_sub(28) / 2))
    } else {
        // 旧版（XP）：24 字节头 + 固定 520 字节（260 个 UTF-16）文件名
        (24usize, ((data.len() - 24) / 2).min(260))
    };
    let bytes = data.get(start..start + max_units * 2)?;
    let mut units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    if let Some(pos) = units.iter().position(|&c| c == 0) {
        units.truncate(pos);
    }
    if units.is_empty() {
        return None;
    }
    let path = String::from_utf16_lossy(&units);
    if path.is_empty() {
        return None;
    }
    Some((path, ft))
}

/// 读取并解析单个 `$I` 记录（`buf` 复用，避免重复分配）
pub fn read_meta(i_path: &str, buf: &mut Vec<u8>) -> Option<ParsedMeta> {
    use std::io::Read;
    let mut f = std::fs::File::open(i_path).ok()?;
    if buf.len() < 2048 {
        buf.resize(2048, 0);
    }
    let n = f.read(&mut buf[..]).ok()?;
    if n == 0 {
        return None;
    }
    let owned;
    let data: &[u8] = if n == buf.len() {
        // 记录超长（原路径很长）：继续读完
        let mut d = buf[..n].to_vec();
        f.read_to_end(&mut d).ok()?;
        owned = d;
        &owned
    } else {
        &buf[..n]
    };
    let (orig_path, ft) = parse_record(data)?;
    let p = Path::new(orig_path.as_str());
    let name = p.file_name().and_then(|s| s.to_str())?;
    if name.is_empty() {
        return None;
    }
    let parent = p.parent()?.to_string_lossy().into_owned();
    Some(ParsedMeta {
        name: name.to_owned(),
        parent,
        time_deleted: filetime_to_unix(ft),
    })
}

/// 打开一个目录枚举句柄：优先 `FindFirstFileExW(FindExInfoBasic + LARGE_FETCH)`，
/// 批量取回目录项比 `FindFirstFileW` 少很多次内核往返（几十万项目录提速明显）。
pub(crate) unsafe fn find_open(wpattern: &[u16], fd: &mut Win32FindDataW) -> *mut c_void {
    let h = unsafe {
        FindFirstFileExW(
            wpattern.as_ptr(),
            FINDEX_INFO_BASIC,
            fd as *mut Win32FindDataW as *mut c_void,
            FINDEX_SEARCH_NAME_MATCH,
            std::ptr::null_mut(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if h != INVALID_HANDLE_VALUE {
        return h;
    }
    unsafe { FindFirstFileW(wpattern.as_ptr(), fd) }
}

/// 给 fastdel 用的枚举步进 / 关闭句柄薄封装
pub(crate) unsafe fn find_next(h: *mut c_void, fd: &mut Win32FindDataW) -> i32 {
    unsafe { FindNextFileW(h, fd) }
}
pub(crate) unsafe fn find_close(h: *mut c_void) {
    unsafe {
        FindClose(h);
    }
}

/// 调试 / 自动化验证用：`RECYCLEBIN_BIN_DIRS` 用分号指定一组自定义“回收站目录”，
/// 让整个应用（列表 / 刷新 / 清空）只读写这些目录，不碰真实回收站。正常使用不设置。
fn env_bins() -> Option<Vec<String>> {
    std::env::var("RECYCLEBIN_BIN_DIRS").ok().and_then(|s| {
        let v: Vec<String> = s
            .split(';')
            .map(|x| x.trim().to_owned())
            .filter(|x| !x.is_empty())
            .collect();
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    })
}

/// 当前用户各盘回收站目录的 (路径, LastWriteTime FILETIME) 签名。
/// 回收站增删条目都会更新该目录的 LastWriteTime，用它判断缓存是否仍然有效。
/// 任何新增/删除都会让签名变化，所以签名一致时可以放心跳过整轮枚举。
pub fn bin_signature() -> Result<Vec<(String, u64)>, String> {
    let bins: Vec<String> = if let Some(v) = env_bins() {
        v.into_iter().filter(|b| Path::new(b).is_dir()).collect()
    } else {
        let sid =
            current_user_sid().ok_or_else(|| crate::i18n::t(crate::i18n::Key::ErrNoSid).to_owned())?;
        fixed_drives()
            .into_iter()
            .map(|d| format!("{d}:\\$Recycle.Bin\\{sid}"))
            .collect()
    };
    let mut out = Vec::new();
    for bin in bins {
        let w = wide(&bin);
        unsafe {
            let mut fd: Win32FindDataW = std::mem::zeroed();
            let h = find_open(&w, &mut fd);
            if h == INVALID_HANDLE_VALUE {
                continue;
            }
            let is_dir = fd.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
            if is_dir {
                out.push((bin.clone(), fd.last_write_ft()));
            }
            FindClose(h);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- 清空加速辅助

/// 当前用户存在回收站目录的盘：`<盘>:\$Recycle.Bin\<SID>`（与 enumerate_all 使用的目录一致）
pub fn bin_dirs() -> Result<Vec<String>, String> {
    if let Some(v) = env_bins() {
        return Ok(v.into_iter().filter(|b| Path::new(b).is_dir()).collect());
    }
    let sid = current_user_sid().ok_or_else(|| crate::i18n::t(crate::i18n::Key::ErrNoSid).to_owned())?;
    Ok(fixed_drives()
        .into_iter()
        .map(|d| format!("{d}:\\$Recycle.Bin\\{sid}"))
        .filter(|b| Path::new(b).is_dir())
        .collect())
}

/// 极速清点：各盘回收站目录里还有多少个 `$R*` 数据项（只看名字，不配对、不读 `$I`）。
/// 用于清空后的确认：目录空了时一次 FindFirstFileEx 直接返回，耗时远低于完整 enumerate_all。
pub fn count_raw_items() -> Result<usize, String> {
    let bins = bin_dirs()?;
    if bins.is_empty() {
        return Ok(0);
    }
    let counts: Vec<usize> = std::thread::scope(|s| {
        let handles: Vec<_> = bins
            .iter()
            .map(|bin| {
                s.spawn(move || {
                    let pattern = wide(&format!("\\\\?\\{bin}\\*"));
                    let mut n = 0usize;
                    unsafe {
                        let mut fd: Win32FindDataW = std::mem::zeroed();
                        let h = find_open(&pattern, &mut fd);
                        if h == INVALID_HANDLE_VALUE {
                            return 0;
                        }
                        loop {
                            if fd.c_file_name[0] == b'$' as u16
                                && (fd.c_file_name[1] == b'R' as u16 || fd.c_file_name[1] == b'r' as u16)
                            {
                                n += 1;
                            }
                            if FindNextFileW(h, &mut fd) == 0 {
                                break;
                            }
                        }
                        FindClose(h);
                    }
                    n
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    Ok(counts.into_iter().sum())
}

#[inline]
fn fold_ascii(u: u16) -> u16 {
    if u < 128 {
        (u as u8).to_ascii_uppercase() as u16
    } else {
        u
    }
}

/// 枚举一个回收站目录（`<盘>:\$Recycle.Bin\<SID>`）
///
/// 名字先统一放进紧凑的 UTF-16 缓冲（不平配、不分配 String）；扫完若整目录没有 `$R`
/// （例如刚清空、只剩待后台清理的 `$I` 记录）直接返回，不再逐条做哈希表插入与字符串分配。
fn enumerate_bin(bin_dir: &str, out: &mut Vec<RawEntry>) {
    let pattern = format!("\\\\?\\{bin_dir}\\*");
    let wpattern = wide(&pattern);

    // flat 里按枚举顺序连续存放所有 $R/$I 名字；*_list 记录 (哈希, 偏移, 长度, ...)
    let mut flat: Vec<u16> = Vec::new();
    let mut r_list: Vec<(u64, u32, u16, bool, u64)> = Vec::new(); // hash, off, len, is_dir, size
    let mut i_list: Vec<(u64, u32, u16, i64)> = Vec::new(); // hash, off, len, deleted_unix
    r_list.reserve(4096);
    i_list.reserve(4096);

    unsafe {
        let mut fd: Win32FindDataW = std::mem::zeroed();
        let h = find_open(&wpattern, &mut fd);
        if h == INVALID_HANDLE_VALUE {
            return;
        }
        loop {
            let len = fd.c_file_name.iter().position(|&c| c == 0).unwrap_or(0);
            if len > 2 && fd.c_file_name[0] == b'$' as u16 {
                let second = fd.c_file_name[1];
                if second == b'R' as u16 || second == b'r' as u16 {
                    let is_dir = fd.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
                    let base = flat.len() as u32;
                    flat.extend_from_slice(&fd.c_file_name[..len]);
                    r_list.push((
                        suffix_hash(&fd.c_file_name[2..len]),
                        base,
                        len as u16,
                        is_dir,
                        if is_dir { 0 } else { fd.file_size() },
                    ));
                } else if second == b'I' as u16 || second == b'i' as u16 {
                    let base = flat.len() as u32;
                    flat.extend_from_slice(&fd.c_file_name[..len]);
                    i_list.push((
                        suffix_hash(&fd.c_file_name[2..len]),
                        base,
                        len as u16,
                        fd.last_write_unix(),
                    ));
                }
            }
            if FindNextFileW(h, &mut fd) == 0 {
                break;
            }
        }
        FindClose(h);
    }

    // 空目录 / 只剩孤儿 $I：没有任何条目可列出，零分配直接返回
    if r_list.is_empty() {
        return;
    }

    // 用 u64 哈希做键（FNV-1a，折叠 ASCII 大小写），配对时再校验后缀
    let mut r_map: HashMap<u64, u32, std::hash::BuildHasherDefault<u64_fnv::FnvHasher>> =
        HashMap::default();
    r_map.reserve(r_list.len());
    for (idx, (hash, _, _, _, _)) in r_list.iter().enumerate() {
        r_map.insert(*hash, idx as u32);
    }

    // 只保留 $R 数据文件仍然存在的条目（还原后残留的孤儿 $I 记录不列出，与 Shell 一致）
    out.reserve(i_list.len());
    for (key, i_off, i_len, deleted) in i_list {
        let ri = match r_map.remove(&key) {
            Some(ri) => ri as usize,
            None => continue,
        };
        let (_, r_off, r_len, is_dir, size) = r_list[ri];
        let r_name = &flat[r_off as usize..r_off as usize + r_len as usize];
        let i_name = &flat[i_off as usize..i_off as usize + i_len as usize];
        // 后缀不区分 ASCII 大小写校验（防 64 位哈希碰撞：宁可不配对也不出错）
        if r_name.len() != i_name.len()
            || !r_name[2..]
                .iter()
                .zip(&i_name[2..])
                .all(|(&a, &b)| fold_ascii(a) == fold_ascii(b))
        {
            continue;
        }
        let r_full = String::from_utf16_lossy(r_name);
        let i_full = String::from_utf16_lossy(i_name);
        let mut id = String::with_capacity(bin_dir.len() + 1 + r_full.len());
        id.push_str(bin_dir);
        id.push('\\');
        id.push_str(&r_full);
        out.push(RawEntry {
            id,
            i_name: i_full,
            is_dir,
            size,
            deleted_unix: deleted,
        });
    }
}

/// 64 位 FNV 的简单 Hasher（给 u64 键用，避免 SipHash 开销）
mod u64_fnv {
    use std::hash::Hasher;

    pub struct FnvHasher(u64);

    impl Default for FnvHasher {
        fn default() -> Self {
            FnvHasher(0xcbf2_9ce4_8422_2325)
        }
    }

    impl Hasher for FnvHasher {
        #[inline]
        fn finish(&self) -> u64 {
            self.0
        }
        #[inline]
        fn write(&mut self, bytes: &[u8]) {
            for &b in bytes {
                self.0 ^= b as u64;
                self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        #[inline]
        fn write_u64(&mut self, i: u64) {
            self.0 ^= i;
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

/// 枚举所有本地磁盘上当前用户的回收站（各盘并行）
pub fn enumerate_all() -> Result<Vec<RawEntry>, String> {
    let t0 = Instant::now();
    let bins: Vec<String> = bin_dirs()?;
    if bins.is_empty() {
        return Ok(Vec::new());
    }
    let results: Vec<Vec<RawEntry>> = std::thread::scope(|s| {
        let handles: Vec<_> = bins
            .iter()
            .map(|bin| {
                s.spawn(move || {
                    let mut v = Vec::new();
                    enumerate_bin(bin, &mut v);
                    v
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    });
    let mut out = Vec::new();
    for mut v in results {
        out.append(&mut v);
    }
    if trace_on() {
        eprintln!(
            "[trace] enumerate_all: drives={} entries={} ms={}",
            bins.len(),
            out.len(),
            t0.elapsed().as_millis()
        );
    }
    Ok(out)
}

// ---------------------------------------------------------------- 目录大小统计

/// 递归统计目录大小与第一层条目数（不跟随符号链接 / 重解析点）
/// 传入的 `root` 应是带 `\\?\` 前缀的路径。
pub fn dir_stats(root: &Path) -> Option<(u64, usize)> {
    let start = verbatim(root.as_os_str());
    if !start.to_string_lossy().starts_with(r"\\?\") {
        return None;
    }

    let mut total: u64 = 0;
    let mut top_entries: usize = 0;
    let mut seen: usize = 0;
    let mut stack: Vec<OsString> = vec![start];
    let mut first = true;

    while let Some(dir) = stack.pop() {
        let mut pat = dir.clone();
        pat.push("\\*");
        let wpat = wide(&pat.to_string_lossy());
        unsafe {
            let mut fd: Win32FindDataW = std::mem::zeroed();
            let h = find_open(&wpat, &mut fd);
            if h == INVALID_HANDLE_VALUE {
                if first {
                    return None;
                }
                first = false;
                continue;
            }
            loop {
                let len = fd.c_file_name.iter().position(|&c| c == 0).unwrap_or(0);
                let is_dot = len == 1 && fd.c_file_name[0] == b'.' as u16;
                let is_dotdot = len == 2
                    && fd.c_file_name[0] == b'.' as u16
                    && fd.c_file_name[1] == b'.' as u16;
                if !is_dot && !is_dotdot && len > 0 {
                    seen += 1;
                    if seen > 5_000_000 {
                        FindClose(h);
                        return None; // 防御性上限
                    }
                    if first {
                        top_entries += 1;
                    }
                    let attrs = fd.dw_file_attributes;
                    if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
                        if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                            let mut child = dir.clone();
                            child.push("\\");
                            let name = OsString::from_wide(&fd.c_file_name[..len]);
                            child.push(name);
                            stack.push(child);
                        }
                    } else {
                        total = total.saturating_add(fd.file_size());
                    }
                }
                if FindNextFileW(h, &mut fd) == 0 {
                    break;
                }
            }
            FindClose(h);
        }
        first = false;
    }
    Some((total, top_entries))
}

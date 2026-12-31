//! 极速并行删除引擎（清空回收站 / 彻底删除专用）。
//!
//! 与第一版（`std::fs` + 逐项 `TrashItem` + 最多 8 线程）相比的优化：
//! - 清空时**不构造 TrashItem、不解析 `$I`**：只在目录项名字上把 `$R*` / `$I*` 配对；
//! - 普通文件只发**一次 `DeleteFileW`**（不先 `symlink_metadata`、不拼 `std::path::Path`）；
//! - 目录树用自建**迭代 DFS**：枚举时直接用 `WIN32_FIND_DATAW` 的属性判断目录 / 只读 /
//!   重解析点，不再对每个子项额外 stat；删除顺序为后序（子先删、目录后删）；
//! - 每线程复用 UTF-16 缓冲（verbatim `\\?\` 路径），逐文件零堆分配；
//! - 线程数默认与逻辑核数相当（可用 `RECYCLEBIN_DEL_WORKERS` 覆盖），256 项一段批量取任务；
//! - 可选进度回调（由调用方节流），清空时底部状态栏实时显示已清理数量。

use std::collections::HashMap;
use std::ffi::c_void;
use std::hash::Hasher;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use crate::scan::{self, FILE_ATTRIBUTE_DIRECTORY, Win32FindDataW};

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const INVALID_HANDLE_VALUE: *mut c_void = !0usize as *mut c_void;
const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_NO_MORE_FILES: u32 = 18;

/// 每段从共享游标领取的任务数（降低原子操作竞争）
const CHUNK: usize = 256;
/// 目录枚举通配符："\*\0"
const SLASH_STAR: [u16; 3] = [b'\\' as u16, b'*' as u16, 0];

#[repr(C)]
struct FileDispositionInfoEx {
    flags: u32,
}

const FILE_DISPOSITION_DELETE: u32 = 0x1;
/// POSIX 语义：SetFileInformationByHandle 成功时立即从目录索引摘除名字（不等句柄关闭）
const FILE_DISPOSITION_POSIX_SEMANTICS: u32 = 0x2;
/// 忽略只读属性（文件带只读也能一次删掉，不必先清属性）
const FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE: u32 = 0x10;
const FILE_DISPOSITION_INFO_EX_CLASS: u32 = 21;
const DELETE_ACCESS: u32 = 0x0001_0000;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
const FILE_SHARE_ALL: u32 = 0x7;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn DeleteFileW(file_name: *const u16) -> i32;
    fn RemoveDirectoryW(path_name: *const u16) -> i32;
    fn GetFileAttributesW(file_name: *const u16) -> u32;
    fn SetFileAttributesW(file_name: *const u16, file_attributes: u32) -> i32;
    fn GetLastError() -> u32;
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *mut c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: *mut c_void,
    ) -> *mut c_void;
    fn SetFileInformationByHandle(
        h_file: *mut c_void,
        file_information_class: u32,
        lp_file_information: *mut c_void,
        dw_buffer_size: u32,
    ) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
}

/// 是否用 POSIX 语义删除普通文件（`RECYCLEBIN_DEL_MODE=posix` 开启；默认关闭）
fn posix_mode() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("RECYCLEBIN_DEL_MODE")
            .map(|v| v.eq_ignore_ascii_case("posix"))
            .unwrap_or(false)
    })
}

/// 用 POSIX 语义删一个普通文件：一次 CreateFileW + SetFileInformationByHandle + CloseHandle。
/// 目录（没有 BACKUP_SEMANTICS 打不开，返回拒绝访问）交给调用方走旧分支。
unsafe fn del_file_posix(p: &[u16]) -> Result<(), u32> {
    unsafe {
        let h = CreateFileW(
            p.as_ptr(),
            DELETE_ACCESS | SYNCHRONIZE_ACCESS,
            FILE_SHARE_ALL,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            let e = GetLastError();
            if gone(e) {
                return Ok(());
            }
            return Err(e);
        }
        let mut info = FileDispositionInfoEx {
            flags: FILE_DISPOSITION_DELETE
                | FILE_DISPOSITION_POSIX_SEMANTICS
                | FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE,
        };
        let r = SetFileInformationByHandle(
            h,
            FILE_DISPOSITION_INFO_EX_CLASS,
            &mut info as *mut FileDispositionInfoEx as *mut c_void,
            std::mem::size_of::<FileDispositionInfoEx>() as u32,
        );
        let e = if r == 0 { GetLastError() } else { 0 };
        CloseHandle(h);
        if r != 0 || gone(e) {
            Ok(())
        } else {
            Err(e)
        }
    }
}

#[inline]
fn gone(e: u32) -> bool {
    e == ERROR_FILE_NOT_FOUND || e == ERROR_PATH_NOT_FOUND
}

/// Win32 错误码 → 系统错误文本
pub fn error_text(code: u32) -> String {
    std::io::Error::from_raw_os_error(code as i32).to_string()
}

/// 默认删除线程数：逻辑核数（2..=16），`RECYCLEBIN_DEL_WORKERS` 可覆盖
pub fn default_workers() -> usize {
    if let Ok(v) = std::env::var("RECYCLEBIN_DEL_WORKERS") {
        if let Ok(n) = v.parse::<usize>() {
            if (1..=128).contains(&n) {
                return n;
            }
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
        .clamp(2, 16)
}

/// 给路径加 `\\?\` 前缀并转成以 NUL 结尾的 UTF-16
fn verbatim_wide(s: &str) -> Vec<u16> {
    let mut v = Vec::with_capacity(s.len() + 8);
    if !s.starts_with(r"\\?\") {
        v.extend("\\\\?\\".encode_utf16());
    }
    v.extend(s.encode_utf16());
    v.push(0);
    v
}

/// `$R...` 的兄弟 `$I...` 记录路径（verbatim UTF-16，含 NUL）；不是 `$R` 开头则 None
fn sibling_record_wide(w: &[u16]) -> Option<Vec<u16>> {
    let body = &w[..w.len() - 1];
    let sep = body.iter().rposition(|&c| c == b'\\' as u16)?;
    let name = &body[sep + 1..];
    if name.len() > 2 && name[0] == b'$' as u16 && name[1] == b'R' as u16 {
        let mut out = Vec::with_capacity(w.len());
        out.extend_from_slice(&body[..sep + 1]);
        out.push(b'$' as u16);
        out.push(b'I' as u16);
        out.extend_from_slice(&name[2..]);
        out.push(0);
        Some(out)
    } else {
        None
    }
}

#[inline]
fn suffix_eq_ci_u16(a: &[u16], b: &[u16]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).all(|(&x, &y)| {
        let lx = if x < 128 { (x as u8).to_ascii_lowercase() as u16 } else { x };
        let ly = if y < 128 { (y as u8).to_ascii_lowercase() as u16 } else { y };
        lx == ly
    })
}

/// 64 位 FNV（与 scan.rs 的 $R/$I 配对哈希一致）
struct Fnv64(u64);
impl Default for Fnv64 {
    fn default() -> Self {
        Fnv64(0xcbf2_9ce4_8422_2325)
    }
}
impl Hasher for Fnv64 {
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
type FnvMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<Fnv64>>;

// ---------------------------------------------------------------- 单线程删除原语

/// 每线程复用的缓冲
struct Scratch {
    path: Vec<u16>,
    search: Vec<u16>,
    fd: Win32FindDataW,
    files: u64,
    dirs: u64,
}

impl Scratch {
    fn new() -> Self {
        Scratch {
            path: Vec::with_capacity(768),
            search: Vec::with_capacity(768),
            fd: unsafe { std::mem::zeroed() },
            files: 0,
            dirs: 0,
        }
    }
}

/// 删除一个文件（`p` 为含 NUL 的 verbatim 路径）。不存在视为成功；只读会清属性后重试一次。
unsafe fn del_file_force(p: &[u16]) -> Result<(), u32> {
    unsafe {
        if DeleteFileW(p.as_ptr()) != 0 {
            return Ok(());
        }
        let e = GetLastError();
        if gone(e) {
            return Ok(());
        }
        if e == ERROR_ACCESS_DENIED {
            let a = GetFileAttributesW(p.as_ptr());
            if a == INVALID_FILE_ATTRIBUTES {
                return if gone(GetLastError()) { Ok(()) } else { Err(e) };
            }
            if a & FILE_ATTRIBUTE_DIRECTORY == 0 && a & FILE_ATTRIBUTE_READONLY != 0 {
                SetFileAttributesW(p.as_ptr(), a & !FILE_ATTRIBUTE_READONLY);
                if DeleteFileW(p.as_ptr()) != 0 {
                    return Ok(());
                }
                let e2 = GetLastError();
                if gone(e2) {
                    return Ok(());
                }
                return Err(e2);
            }
        }
        Err(e)
    }
}

/// 删除一个空的（或只剩可忽略项的）目录；不存在视为成功；只读目录清属性后重试一次。
unsafe fn rm_dir(p: &[u16]) -> Result<(), u32> {
    unsafe {
        if RemoveDirectoryW(p.as_ptr()) != 0 {
            return Ok(());
        }
        let e = GetLastError();
        if gone(e) {
            return Ok(());
        }
        if e == ERROR_ACCESS_DENIED {
            let a = GetFileAttributesW(p.as_ptr());
            if a == INVALID_FILE_ATTRIBUTES {
                return if gone(GetLastError()) { Ok(()) } else { Err(e) };
            }
            if a & FILE_ATTRIBUTE_READONLY != 0 {
                SetFileAttributesW(p.as_ptr(), a & !FILE_ATTRIBUTE_READONLY);
                if RemoveDirectoryW(p.as_ptr()) != 0 {
                    return Ok(());
                }
                let e2 = GetLastError();
                if gone(e2) {
                    return Ok(());
                }
                return Err(e2);
            }
        }
        Err(e)
    }
}

/// 删除文件：属性已知（来自目录枚举的 WIN32_FIND_DATAW），只读时直接清属性重试
#[inline]
unsafe fn del_file_known(p: &[u16], attrs: u32) -> Result<(), u32> {
    unsafe {
        if DeleteFileW(p.as_ptr()) != 0 {
            return Ok(());
        }
        let e = GetLastError();
        if gone(e) {
            return Ok(());
        }
        if e == ERROR_ACCESS_DENIED && attrs & FILE_ATTRIBUTE_READONLY != 0 {
            SetFileAttributesW(p.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY);
            if DeleteFileW(p.as_ptr()) != 0 {
                return Ok(());
            }
            let e2 = GetLastError();
            if gone(e2) {
                return Ok(());
            }
            return Err(e2);
        }
        Err(e)
    }
}

/// 迭代 DFS 删除整棵目录树（`root` 为不含 NUL 的 verbatim 路径）。
/// 返回第一个错误码（仍会尽量把能删的都删掉）；目录链接只删链接本身。
unsafe fn delete_tree(root: &[u16], sc: &mut Scratch) -> Result<(), u32> {
    let mut first_err: Option<u32> = None;
    // (目录路径, 是否收尾)：收尾 = 子项都处理完后 RemoveDirectoryW
    let mut stack: Vec<(Vec<u16>, bool)> = Vec::with_capacity(24);
    stack.push((root.to_vec(), false));
    while let Some((dir, finalize)) = stack.pop() {
        if finalize {
            sc.path.clear();
            sc.path.extend_from_slice(&dir);
            sc.path.push(0);
            match unsafe { rm_dir(&sc.path) } {
                Ok(()) => sc.dirs += 1,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
            continue;
        }
        // 先压入自己的收尾标记，再把子目录压栈 → 出栈顺序保证子目录全部删完才轮到自己
        stack.push((dir.clone(), true));
        sc.search.clear();
        sc.search.extend_from_slice(&dir);
        sc.search.extend_from_slice(&SLASH_STAR);
        let h = unsafe { scan::find_open(&sc.search, &mut sc.fd) };
        if h == INVALID_HANDLE_VALUE {
            let e = unsafe { GetLastError() };
            // 目录为空（ERROR_FILE_NOT_FOUND）或已不存在：继续收尾即可
            if !(e == ERROR_FILE_NOT_FOUND || e == ERROR_NO_MORE_FILES || gone(e)) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            continue;
        }
        loop {
            let len = sc.fd.c_file_name.iter().position(|&c| c == 0).unwrap_or(0);
            let is_dot = len == 1 && sc.fd.c_file_name[0] == b'.' as u16;
            let is_dotdot =
                len == 2 && sc.fd.c_file_name[0] == b'.' as u16 && sc.fd.c_file_name[1] == b'.' as u16;
            if len > 0 && !is_dot && !is_dotdot {
                let attrs = sc.fd.dw_file_attributes;
                sc.path.clear();
                sc.path.extend_from_slice(&dir);
                sc.path.push(b'\\' as u16);
                sc.path.extend_from_slice(&sc.fd.c_file_name[..len]);
                sc.path.push(0);
                if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
                    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        // 目录链接（联接 / 符号链接）：只删链接本身，不跟进去
                        match unsafe { rm_dir(&sc.path) } {
                            Ok(()) => sc.dirs += 1,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(e);
                                }
                            }
                        }
                    } else {
                        let child = sc.path[..sc.path.len() - 1].to_vec();
                        stack.push((child, false));
                    }
                } else {
                    match unsafe { del_file_known(&sc.path, attrs) } {
                        Ok(()) => sc.files += 1,
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                }
            }
            if unsafe { scan::find_next(h, &mut sc.fd) } == 0 {
                break;
            }
        }
        unsafe { scan::find_close(h) };
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// 删除 `sc.path` 里的 `$R` 载荷（文件 / 目录树 / 链接）。
/// 热路径：普通文件一次 `DeleteFileW` 即成功；只有目录或只读等特殊情况才多走几步。
unsafe fn delete_payload(sc: &mut Scratch) -> Result<(), u32> {
    unsafe {
        if posix_mode() {
            match del_file_posix(&sc.path) {
                Ok(()) => {
                    sc.files += 1;
                    return Ok(());
                }
                Err(ERROR_ACCESS_DENIED) => {} // 可能是目录，交给下面的旧分支
                Err(e) => return Err(e),
            }
        }
        if DeleteFileW(sc.path.as_ptr()) != 0 {
            sc.files += 1;
            return Ok(());
        }
        let e = GetLastError();
        if gone(e) {
            return Ok(());
        }
        if e != ERROR_ACCESS_DENIED {
            return Err(e);
        }
        let a = GetFileAttributesW(sc.path.as_ptr());
        if a == INVALID_FILE_ATTRIBUTES {
            return if gone(GetLastError()) { Ok(()) } else { Err(e) };
        }
        if a & FILE_ATTRIBUTE_DIRECTORY != 0 {
            if a & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                let r = rm_dir(&sc.path);
                if r.is_ok() {
                    sc.dirs += 1;
                }
                return r;
            }
            let root = sc.path[..sc.path.len() - 1].to_vec();
            return delete_tree(&root, sc);
        }
        if a & FILE_ATTRIBUTE_READONLY != 0 {
            SetFileAttributesW(sc.path.as_ptr(), a & !FILE_ATTRIBUTE_READONLY);
            // 属性已清，直接再试一次 DeleteFileW（不再查属性）
            if DeleteFileW(sc.path.as_ptr()) != 0 {
                sc.files += 1;
                return Ok(());
            }
            let e2 = GetLastError();
            if gone(e2) {
                return Ok(());
            }
            return Err(e2);
        }
        Err(e)
    }
}

// ---------------------------------------------------------------- 清空回收站

#[derive(Clone, Copy)]
struct Task {
    bin: u16,
    r_off: u32,
    r_len: u16,
    i_off: u32,
    /// 0 表示无配对 `$I`；`r_len == 0` 且 `i_len > 0` 表示孤儿 `$I`
    i_len: u16,
}

struct BinScan {
    /// 每个盘的 verbatim 目录前缀（以 `\` 结尾，不含 NUL）
    prefixes: Vec<Vec<u16>>,
    tasks: Vec<Task>,
    names: Vec<u16>,
}

/// 只按名字扫描各盘回收站：`$R*` 与 `$I*` 按后缀配对（不开任何 `$I`、不构造对象树）
fn scan_bins(bins: &[String]) -> BinScan {
    let mut bs = BinScan {
        prefixes: Vec::with_capacity(bins.len()),
        tasks: Vec::new(),
        names: Vec::new(),
    };
    for (bi, bin) in bins.iter().enumerate() {
        let mut prefix: Vec<u16> = if bin.starts_with(r"\\?\") {
            bin.clone()
        } else {
            format!("\\\\?\\{bin}")
        }
        .encode_utf16()
        .collect();
        if prefix.last() != Some(&(b'\\' as u16)) {
            prefix.push(b'\\' as u16);
        }
        let mut pattern = prefix.clone();
        pattern.push(b'*' as u16);
        pattern.push(0);
        bs.prefixes.push(prefix);

        let mut r_list: Vec<(u64, u32, u16)> = Vec::with_capacity(4096);
        let mut i_map: FnvMap<u64, (u32, u16)> = FnvMap::default();
        i_map.reserve(4096);
        unsafe {
            let mut fd: Win32FindDataW = std::mem::zeroed();
            let h = scan::find_open(&pattern, &mut fd);
            if h != INVALID_HANDLE_VALUE {
                loop {
                    let len = fd.c_file_name.iter().position(|&c| c == 0).unwrap_or(0);
                    if len > 2 && fd.c_file_name[0] == b'$' as u16 {
                        let second = fd.c_file_name[1];
                        if second == b'R' as u16 || second == b'r' as u16 {
                            let off = bs.names.len() as u32;
                            bs.names.extend_from_slice(&fd.c_file_name[..len]);
                            r_list.push((scan::suffix_hash(&fd.c_file_name[2..len]), off, len as u16));
                        } else if second == b'I' as u16 || second == b'i' as u16 {
                            let off = bs.names.len() as u32;
                            bs.names.extend_from_slice(&fd.c_file_name[..len]);
                            i_map.insert(
                                scan::suffix_hash(&fd.c_file_name[2..len]),
                                (off, len as u16),
                            );
                        }
                    }
                    if scan::find_next(h, &mut fd) == 0 {
                        break;
                    }
                }
                scan::find_close(h);
            }
        }
        for (hash, r_off, r_len) in r_list {
            let mut i_off = 0u32;
            let mut i_len = 0u16;
            if let Some((io, il)) = i_map.remove(&hash) {
                let r_suf = &bs.names[r_off as usize + 2..r_off as usize + r_len as usize];
                let i_suf = &bs.names[io as usize + 2..io as usize + il as usize];
                if suffix_eq_ci_u16(r_suf, i_suf) {
                    i_off = io;
                    i_len = il;
                }
            }
            bs.tasks.push(Task {
                bin: bi as u16,
                r_off,
                r_len,
                i_off,
                i_len,
            });
        }
        // 剩余的 $I：没有对应 $R 的孤儿记录，一并清掉
        for (_, (io, il)) in i_map {
            bs.tasks.push(Task {
                bin: bi as u16,
                r_off: 0,
                r_len: 0,
                i_off: io,
                i_len: il,
            });
        }
    }
    bs
}

pub struct EmptyReport {
    /// 参与删除的 `$R` 条目数（= 清空前回收站里的条目数）
    pub payloads: usize,
    pub files: u64,
    pub dirs: u64,
    /// 失败条目：(`$R` 完整路径, Win32 错误码)
    pub failures: Vec<(String, u32)>,
    pub workers: usize,
    pub enum_ms: u128,
    pub delete_ms: u128,
}

fn trace_on() -> bool {
    std::env::var_os("RECYCLEBIN_TRACE").is_some()
}

/// 后台清理 `$I` 记录的结果
pub struct CleanupStats {
    pub records: u64,
    pub skipped: u64,
    pub failures: u64,
    pub ms: u128,
}

/// 后台清理 `$I` 记录的句柄（不 join 就自然在后台跑完）
pub struct Cleanup {
    handle: Option<std::thread::JoinHandle<CleanupStats>>,
}

impl Cleanup {
    /// 等待后台清理结束（单元测试 / 探针用；界面流程不等待）
    pub fn join(mut self) -> CleanupStats {
        self.handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or(CleanupStats {
                records: 0,
                skipped: 0,
                failures: 0,
                ms: 0,
            })
    }
}

struct CleanupJob {
    prefixes: Vec<Vec<u16>>,
    names: Vec<u16>,
    tasks: Vec<Task>,
    failed: Vec<bool>,
}

/// 后台删除 `$I` 记录：
/// - 成功删掉 `$R` 的条目 → 删对应 `$I`；
/// - 删 `$R` 失败的条目 → 保留 `$I`（条目仍要在回收站里可见）；
/// - 删 `$I` 前先看一眼 `$R` 是否又出现（名字被新删除的条目复用）→ 出现则跳过，绝不动新条目的记录。
fn run_cleanup(job: CleanupJob, workers: usize) -> CleanupStats {
    let t0 = Instant::now();
    let total = job.tasks.len();
    let workers = workers.max(1).min(8).min(total.max(1));
    let cursor = AtomicUsize::new(0);
    let stats: Vec<(u64, u64, u64)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let cursor = &cursor;
            let job = &job;
            handles.push(s.spawn(move || -> (u64, u64, u64) {
                let mut sc = Scratch::new();
                let mut rec = 0u64;
                let mut skip = 0u64;
                let mut fail = 0u64;
                loop {
                    let start = cursor.fetch_add(CHUNK, Ordering::Relaxed);
                    if start >= total {
                        break;
                    }
                    let end = (start + CHUNK).min(total);
                    for idx in start..end {
                        let t = job.tasks[idx];
                        let prefix = &job.prefixes[t.bin as usize];
                        if t.r_len > 0 {
                            if job.failed[idx] {
                                continue;
                            }
                            // 防名字复用：$R 又出现（刚删进来的新条目）→ 跳过它的 $I
                            sc.path.clear();
                            sc.path.extend_from_slice(prefix);
                            sc.path.extend_from_slice(
                                &job.names[t.r_off as usize..t.r_off as usize + t.r_len as usize],
                            );
                            sc.path.push(0);
                            let a = unsafe { GetFileAttributesW(sc.path.as_ptr()) };
                            if a != INVALID_FILE_ATTRIBUTES {
                                skip += 1;
                                continue;
                            }
                        } else if t.i_len > 2 {
                            // 孤儿 `$I`：删前再确认一次其 `$R` 真的不存在（扫描之后可能有新条目复用了同名）
                            sc.path.clear();
                            sc.path.extend_from_slice(prefix);
                            sc.path.push(b'$' as u16);
                            sc.path.push(b'R' as u16);
                            sc.path.extend_from_slice(
                                &job.names[t.i_off as usize + 2..t.i_off as usize + t.i_len as usize],
                            );
                            sc.path.push(0);
                            if unsafe { GetFileAttributesW(sc.path.as_ptr()) } != INVALID_FILE_ATTRIBUTES
                            {
                                skip += 1;
                                continue;
                            }
                        }
                        if t.i_len > 0 {
                            sc.path.clear();
                            sc.path.extend_from_slice(prefix);
                            sc.path.extend_from_slice(
                                &job.names[t.i_off as usize..t.i_off as usize + t.i_len as usize],
                            );
                            sc.path.push(0);
                            match unsafe { del_file_force(&sc.path) } {
                                Ok(()) => rec += 1,
                                Err(_) => fail += 1,
                            }
                        }
                    }
                }
                (rec, skip, fail)
            }));
        }
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect::<Vec<_>>()
    });
    let (mut records, mut skipped, mut failures) = (0u64, 0u64, 0u64);
    for (r, s, f) in stats {
        records += r;
        skipped += s;
        failures += f;
    }
    let ms = t0.elapsed().as_millis();
    if trace_on() {
        eprintln!(
            "[trace] fastdel cleanup: tasks={} records_deleted={} skipped={} fail={} workers={} ms={}",
            total, records, skipped, failures, workers, ms
        );
    }
    CleanupStats {
        records,
        skipped,
        failures,
        ms,
    }
}

/// 清空内核：第一阶段（阻塞）只删 `$R` 载荷；`$I` 记录在 `defer_records == false` 时同步删，
/// 否则交给后台线程（见 `empty_bins_deferred`）。
fn empty_bins_impl(
    bins: &[String],
    workers: usize,
    progress: Option<&(dyn Fn(usize, usize) + Sync)>,
    defer_records: bool,
) -> (EmptyReport, Option<Cleanup>) {
    let t0 = Instant::now();
    let bs = scan_bins(bins);
    let enum_ms = t0.elapsed().as_millis();
    let total = bs.tasks.len();
    let payloads = bs.tasks.iter().filter(|t| t.r_len > 0).count();
    let workers = workers.max(1).min(payloads.max(1));
    let cursor = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let failures: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());

    // ---- 第一阶段：并行删 $R 载荷（文件：一次 DeleteFileW；目录：迭代 DFS 后序删整棵树）
    let t1 = Instant::now();
    let stats: Vec<(u64, u64)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let cursor = &cursor;
            let done = &done;
            let failures = &failures;
            let bs = &bs;
            handles.push(s.spawn(move || -> (u64, u64) {
                let mut sc = Scratch::new();
                let mut local_fail: Vec<(usize, u32)> = Vec::new();
                loop {
                    let start = cursor.fetch_add(CHUNK, Ordering::Relaxed);
                    if start >= total {
                        break;
                    }
                    let end = (start + CHUNK).min(total);
                    for idx in start..end {
                        let t = bs.tasks[idx];
                        if t.r_len == 0 {
                            continue; // 孤儿 $I：留给 $I 清理阶段
                        }
                        let prefix = &bs.prefixes[t.bin as usize];
                        sc.path.clear();
                        sc.path.extend_from_slice(prefix);
                        sc.path.extend_from_slice(
                            &bs.names[t.r_off as usize..t.r_off as usize + t.r_len as usize],
                        );
                        sc.path.push(0);
                        if let Err(code) = unsafe { delete_payload(&mut sc) } {
                            local_fail.push((idx, code));
                        }
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Some(cb) = progress {
                        cb(done.load(Ordering::Relaxed), payloads);
                    }
                }
                if !local_fail.is_empty() {
                    failures.lock().unwrap().extend(local_fail);
                }
                (sc.files, sc.dirs)
            }));
        }
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect::<Vec<_>>()
    });
    let delete_ms = t1.elapsed().as_millis();
    let mut files = 0u64;
    let mut dirs = 0u64;
    for (f, d) in stats {
        files += f;
        dirs += d;
    }
    let raw_failures = failures.into_inner().unwrap();
    let mut failed = vec![false; total];
    let mut report_failures: Vec<(String, u32)> = Vec::with_capacity(raw_failures.len());
    for (idx, code) in &raw_failures {
        failed[*idx] = true;
        let t = bs.tasks[*idx];
        let name = String::from_utf16_lossy(&bs.names[t.r_off as usize..t.r_off as usize + t.r_len as usize]);
        report_failures.push((format!("{}\\{}", bins[t.bin as usize], name), *code));
    }
    if trace_on() {
        eprintln!(
            "[trace] fastdel empty phase1($R): bins={} tasks={} payloads={} files={} dirs={} fail={} workers={} scan_names={}ms delete={}ms",
            bins.len(), total, payloads, files, dirs, report_failures.len(), workers, enum_ms, delete_ms
        );
    }

    // ---- 第二阶段：删 $I 记录（同步或后台）
    let job = CleanupJob {
        prefixes: bs.prefixes,
        names: bs.names,
        tasks: bs.tasks,
        failed,
    };
    let cleanup = if defer_records {
        let cleanup_workers = workers.min(8);
        std::thread::Builder::new()
            .name("recyclebin-record-cleanup".into())
            .spawn(move || run_cleanup(job, cleanup_workers))
            .ok()
            .map(|handle| Cleanup {
                handle: Some(handle),
            })
    } else {
        let _ = run_cleanup(job, workers.min(8));
        None
    };

    (
        EmptyReport {
            payloads,
            files,
            dirs,
            failures: report_failures,
            workers,
            enum_ms,
            delete_ms,
        },
        cleanup,
    )
}

/// 清空一组回收站目录（同步：`$R` 载荷和 `$I` 记录全部删完才返回）。
/// `progress(done, total)` 由各工作线程在每段任务结束时调用（调用方负责节流）。
pub fn empty_bins(
    bins: &[String],
    workers: usize,
    progress: Option<&(dyn Fn(usize, usize) + Sync)>,
) -> EmptyReport {
    empty_bins_impl(bins, workers, progress, false).0
}

/// 清空一组回收站目录（清空回收站界面用）：
/// 阻塞阶段只删 `$R` 载荷（占磁盘空间、决定列表是否有内容），全部删完立即返回；
/// `$I` 记录（几百字节的索引文件，不影响列表/空间统计）交给后台线程慢慢清理，
/// 返回的 `Cleanup` 不 join 就随后台线程自然跑完。
pub fn empty_bins_deferred(
    bins: &[String],
    workers: usize,
    progress: Option<&(dyn Fn(usize, usize) + Sync)>,
) -> (EmptyReport, Option<Cleanup>) {
    empty_bins_impl(bins, workers, progress, true)
}

/// 只清理孤儿 `$I` 记录（配对 `$R` 早已不存在的索引文件）。
/// 用途：清空回收站时窗口在后台 `$I` 清理完成前被关闭 / 进程异常退出后，
/// 下次启动自动收尾；也避免残留的孤儿 `$I` 让 Windows 判定“回收站已损坏”。
/// 只删孤儿记录，任何仍有 `$R` 的条目一律不动。
pub fn clean_orphans(bins: &[String], workers: usize) -> CleanupStats {
    let bs = scan_bins(bins);
    let orphans: Vec<Task> = bs
        .tasks
        .into_iter()
        .filter(|t| t.r_len == 0 && t.i_len > 2)
        .collect();
    let total = orphans.len();
    if total == 0 {
        return CleanupStats {
            records: 0,
            skipped: 0,
            failures: 0,
            ms: 0,
        };
    }
    let job = CleanupJob {
        prefixes: bs.prefixes,
        names: bs.names,
        tasks: orphans,
        failed: vec![false; total],
    };
    run_cleanup(job, workers)
}

// ---------------------------------------------------------------- 彻底删除（按路径批量）

pub struct DeleteReport {
    /// 失败列表：(入参下标, Win32 错误码)
    pub failures: Vec<(usize, u32)>,
    pub files: u64,
    pub dirs: u64,
    pub ms: u128,
}

/// 并行删除一批 `$R` 路径（文件 / 目录树 / 链接）；成功时顺带删掉同名 `$I` 记录。
pub fn delete_paths(paths: &[String], workers: usize) -> DeleteReport {
    let t0 = Instant::now();
    let wide_paths: Vec<Vec<u16>> = paths.iter().map(|p| verbatim_wide(p)).collect();
    let siblings: Vec<Option<Vec<u16>>> = wide_paths.iter().map(|w| sibling_record_wide(w)).collect();
    let total = wide_paths.len();
    let workers = workers.max(1).min(total.max(1));
    let cursor = AtomicUsize::new(0);
    let failures: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());
    let stats: Vec<(u64, u64)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let cursor = &cursor;
            let failures = &failures;
            let wide_paths = &wide_paths;
            let siblings = &siblings;
            handles.push(s.spawn(move || -> (u64, u64) {
                let mut sc = Scratch::new();
                let mut local_fail: Vec<(usize, u32)> = Vec::new();
                loop {
                    let start = cursor.fetch_add(CHUNK, Ordering::Relaxed);
                    if start >= total {
                        break;
                    }
                    let end = (start + CHUNK).min(total);
                    for idx in start..end {
                        sc.path.clear();
                        sc.path.extend_from_slice(&wide_paths[idx]);
                        let res = unsafe { delete_payload(&mut sc) };
                        match res {
                            Ok(()) => {
                                if let Some(sib) = &siblings[idx] {
                                    let _ = unsafe { del_file_force(sib) };
                                }
                            }
                            Err(code) => local_fail.push((idx, code)),
                        }
                    }
                }
                if !local_fail.is_empty() {
                    failures.lock().unwrap().extend(local_fail);
                }
                (sc.files, sc.dirs)
            }));
        }
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect::<Vec<_>>()
    });
    let mut files = 0u64;
    let mut dirs = 0u64;
    for (f, d) in stats {
        files += f;
        dirs += d;
    }
    let mut failures = failures.into_inner().unwrap();
    failures.sort_unstable_by_key(|x| x.0);
    let ms = t0.elapsed().as_millis();
    if trace_on() {
        eprintln!(
            "[trace] fastdel paths: n={} files={} dirs={} fail={} workers={} ms={}",
            total,
            files,
            dirs,
            failures.len(),
            workers,
            ms
        );
    }
    DeleteReport {
        failures,
        files,
        dirs,
        ms,
    }
}

// ---------------------------------------------------------------- 单元测试（只碰临时目录，不碰真实回收站）

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("recyclebin-fastdel-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn deletes_files_readonly_and_nested_trees() {
        let root = tmpdir("tree");
        // 模拟一个回收站目录：$R 文件（含只读）、$R 目录树（嵌套 + 只读文件 + 只读目录）、$I 记录
        fs::write(root.join("$RAAAAAA.txt"), b"hello").unwrap();
        fs::write(root.join("$IAAAAAA.txt"), b"rec").unwrap();
        let ro = root.join("$RBBBBBB.bin");
        fs::write(&ro, vec![0u8; 4096]).unwrap();
        let mut perm = fs::metadata(&ro).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&ro, perm).unwrap();
        fs::write(root.join("$IBBBBBB.bin"), b"rec").unwrap();

        let tree = root.join("$RCCCCCC");
        let sub = tree.join("sub");
        let deep = sub.join("deep");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(tree.join("empty")).unwrap();
        fs::write(tree.join("a.txt"), b"1").unwrap();
        fs::write(sub.join("b.txt"), b"2").unwrap();
        fs::write(deep.join("c.txt"), b"3").unwrap();
        let ro_inner = deep.join("ro.txt");
        fs::write(&ro_inner, b"ro").unwrap();
        let mut perm = fs::metadata(&ro_inner).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&ro_inner, perm).unwrap();
        fs::write(root.join("$ICCCCCC"), b"rec").unwrap();
        // 无关文件（desktop.ini）不能被删
        fs::write(root.join("desktop.ini"), b"keep").unwrap();

        let rep = empty_bins(&[root.to_string_lossy().to_string()], 4, None);
        assert!(rep.failures.is_empty(), "failures: {:?}", rep.failures);
        assert_eq!(rep.payloads, 3);
        assert!(root.join("desktop.ini").exists());
        for n in ["$RAAAAAA.txt", "$IAAAAAA.txt", "$RBBBBBB.bin", "$IBBBBBB.bin", "$RCCCCCC", "$ICCCCCC"] {
            assert!(!root.join(n).exists(), "{n} 应已删除");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_orphans_only_removes_unpaired_records() {
        let root = tmpdir("orphans");
        // 孤儿 $I：没有对应 $R → 应删除
        fs::write(root.join("$IORPHAN1.bin"), b"rec").unwrap();
        fs::write(root.join("$I0RG2.bin"), b"rec").unwrap();
        // 正常的 $R+$I 对 → 都不能动
        fs::write(root.join("$RGOOD01.txt"), b"data").unwrap();
        fs::write(root.join("$IGOOD01.txt"), b"rec").unwrap();
        // 无关文件 → 不能动
        fs::write(root.join("desktop.ini"), b"keep").unwrap();

        let bins = vec![root.to_string_lossy().to_string()];
        let st = clean_orphans(&bins, 4);
        assert_eq!(st.records, 2);
        assert_eq!(st.failures, 0);
        assert!(!root.join("$IORPHAN1.bin").exists());
        assert!(!root.join("$I0RG2.bin").exists());
        assert!(root.join("$RGOOD01.txt").exists());
        assert!(root.join("$IGOOD01.txt").exists());
        assert!(root.join("desktop.ini").exists());
        // 再跑一次无事可做
        let st2 = clean_orphans(&bins, 4);
        assert_eq!(st2.records, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_paths_removes_sibling_record() {
        let root = tmpdir("paths");
        let a = root.join("$RDDDDDD.txt");
        fs::write(&a, b"x").unwrap();
        fs::write(root.join("$IDDDDDD.txt"), b"rec").unwrap();
        let sub = root.join("$REEEEEE");
        fs::create_dir_all(sub.join("x")).unwrap();
        fs::write(sub.join("x").join("y.txt"), b"y").unwrap();
        fs::write(root.join("$IEEEEEE"), b"rec").unwrap();

        let paths = vec![
            a.to_string_lossy().to_string(),
            sub.to_string_lossy().to_string(),
        ];
        let rep = delete_paths(&paths, 2);
        assert!(rep.failures.is_empty(), "failures: {:?}", rep.failures);
        assert!(!a.exists() && !sub.exists());
        assert!(!root.join("$IDDDDDD.txt").exists());
        assert!(!root.join("$IEEEEEE").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counts_only_dollar_r() {
        let root = tmpdir("count");
        fs::write(root.join("$R1.txt"), b"").unwrap();
        fs::write(root.join("$I1.txt"), b"").unwrap();
        fs::write(root.join("$R2.txt"), b"").unwrap();
        fs::write(root.join("other.txt"), b"").unwrap();
        let pat: Vec<u16> = format!("\\\\?\\{}\\*", root.display()).encode_utf16().chain(std::iter::once(0)).collect();
        let mut n = 0;
        unsafe {
            let mut fd: Win32FindDataW = std::mem::zeroed();
            let h = scan::find_open(&pat, &mut fd);
            assert_ne!(h, INVALID_HANDLE_VALUE);
            loop {
                if fd.c_file_name[0] == b'$' as u16 && fd.c_file_name[1] == b'R' as u16 {
                    n += 1;
                }
                if scan::find_next(h, &mut fd) == 0 {
                    break;
                }
            }
            scan::find_close(h);
        }
        assert_eq!(n, 2);
        let _ = fs::remove_dir_all(&root);
    }
}
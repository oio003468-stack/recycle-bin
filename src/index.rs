//! 回收站索引缓存：`$I` 解析结果（原名 / 原位置 / 删除时间）与目录大小统计，
//! 持久化到 `%LOCALAPPDATA%\RecycleBin\recycle-index.bin`。
//!
//! 有了缓存后，每次启动只需确认回收站目录有没有变化（目录时间戳签名），
//! 没变化就直接用缓存出列表（不枚举、不打开 `$I`）；
//! 变了才枚举目录并把新出现的条目交给后台解析。
//!
//! 文件格式：
//! - magic `LSHIDX04`（兼容读取旧版 `LSHIDX03` / `LSHIDX02`）
//! - 回收站目录签名（路径 + 目录 LastWriteTime FILETIME）
//! - 父目录字符串池（去重）
//! - 每条：id、name、parent_idx、time_deleted、dir_stats(可选)、is_dir、size
//!
//! 内存结构：
//! - `entries`：扁平条目表，`LSHIDX04` 落盘时按默认视图顺序（删除时间降序、id 升序）写出，
//!   加载后就是排好序的，界面首次出列表连排序都不用；
//! - `idx`：id → entries 下标 的紧凑哈希索引（只存 u32 下标，4MB 级别，对缓存友好）。
//!   加载时多线程解析成有序分段后只需串行建一次索引（几十毫秒），没有大头串行合并。

use std::collections::HashSet;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAGIC_V4: &[u8; 8] = b"LSHIDX04";
const MAGIC_V3: &[u8; 8] = b"LSHIDX03";
const MAGIC_V2: &[u8; 8] = b"LSHIDX02";

/// 更快的 Hasher（FxHash 风格），给 65 万个路径字符串键用，比默认 SipHash 快数倍
#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}
const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
impl FxHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.hash = (self.hash.rotate_left(5) ^ w).wrapping_mul(FX_SEED);
    }
}
impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut b = bytes;
        while b.len() >= 8 {
            self.add(u64::from_le_bytes(b[..8].try_into().unwrap()));
            b = &b[8..];
        }
        if b.len() >= 4 {
            self.add(u32::from_le_bytes(b[..4].try_into().unwrap()) as u64);
            b = &b[4..];
        }
        if b.len() >= 2 {
            self.add(u16::from_le_bytes(b[..2].try_into().unwrap()) as u64);
            b = &b[2..];
        }
        if let Some(&x) = b.first() {
            self.add(x as u64);
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}
#[inline]
fn fx_hash(s: &str) -> u64 {
    let mut h = FxHasher::default();
    h.write(s.as_bytes());
    h.finish()
}
/// 雪崩混合：FxHash 对“长公共前缀 + 相似短后缀”的路径串低位分布很差（实测线性探测平均 185 步），
/// 过一遍 splitmix64 终混后低位均匀（平均 ~1.6 步）
#[inline]
fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 单个条目的缓存信息
pub struct Meta {
    pub name: String,
    pub parent: Arc<str>,
    pub time_deleted: i64,
    /// 目录递归大小与第一层条目数（算过后缓存）
    pub dir_stats: Option<(u64, usize)>,
    /// 是否文件夹（来自 `$R` 枚举属性；旧版缓存没有此字段，枚举时补齐）
    pub is_dir: bool,
    /// 文件大小（`$R` 大小；目录为 0；旧版缓存枚举时补齐）
    pub size: u64,
}

/// 条目表的一行（键 `$R` 完整路径 + 元数据）
pub struct Entry {
    pub id: String,
    pub meta: Meta,
}

/// id → entries 下标的开放寻址索引（slots 里存 下标+1，0 表示空位）
struct IdIndex {
    slots: Vec<u32>,
    mask: usize,
}
impl IdIndex {
    fn with_capacity(n: usize) -> Self {
        // 负载因子 ≤ 0.67：652,370 条 → 1,048,576 槽（4 MB），查表几乎都在缓存里
        let cap = (n.saturating_mul(3) / 2).next_power_of_two().max(16);
        Self {
            slots: vec![0u32; cap],
            mask: cap - 1,
        }
    }
    fn build(entries: &[Entry]) -> Self {
        let mut idx = Self::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            idx.insert_hashed(mix64(fx_hash(&e.id)), i);
        }
        idx
    }
    #[inline]
    fn insert_hashed(&mut self, hash: u64, i: usize) {
        let mut s = (hash as usize) & self.mask;
        while self.slots[s] != 0 {
            s = (s + 1) & self.mask;
        }
        self.slots[s] = (i as u32) + 1;
    }
    #[inline]
    fn find(&self, entries: &[Entry], id: &str) -> Option<usize> {
        let hash = mix64(fx_hash(id));
        let mut s = (hash as usize) & self.mask;
        loop {
            let v = self.slots[s];
            if v == 0 {
                return None;
            }
            let i = (v - 1) as usize;
            if entries[i].id == id {
                return Some(i);
            }
            s = (s + 1) & self.mask;
        }
    }
}

pub struct Cache {
    /// 扁平条目表；`sorted == true` 时已按默认视图顺序排列
    pub entries: Vec<Entry>,
    idx: IdIndex,
    /// 上次落盘时各回收站目录的 (路径, LastWriteTime FILETIME)
    pub sig: Vec<(String, u64)>,
    /// `entries` 是否已按默认视图顺序（删除时间降序、id 升序）排好——`LSHIDX04` 落盘时排好，
    /// 加载后直接就是默认视图，启动不用再排序
    pub sorted: bool,
    pub dirty: bool,
    last_save: Instant,
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let mut p = PathBuf::from(base);
    p.push("RecycleBin");
    p.push("recycle-index.bin");
    Some(p)
}

impl Cache {
    pub fn load() -> Self {
        let t0 = Instant::now();
        let mut c = Cache {
            entries: Vec::new(),
            idx: IdIndex::with_capacity(0),
            sig: Vec::new(),
            sorted: false,
            dirty: false,
            last_save: Instant::now(),
        };
        let Some(path) = cache_path() else {
            return c;
        };
        let t_read = Instant::now();
        let Ok(data) = std::fs::read(&path) else {
            return c;
        };
        let read_ms = t_read.elapsed().as_millis();
        let t_parse = Instant::now();
        if let Some((entries, sig, sorted)) = parse_cache(&data) {
            c.entries = entries;
            c.idx = IdIndex::build(&c.entries);
            c.sig = sig;
            c.sorted = sorted;
        }
        if std::env::var_os("RECYCLEBIN_TRACE").is_some() {
            eprintln!(
                "[trace] cache load: entries={} sorted={} ms={} (read {}ms, bytes={}, parse {}ms)",
                c.entries.len(),
                c.sorted,
                t0.elapsed().as_millis(),
                read_ms,
                data.len(),
                t_parse.elapsed().as_millis()
            );
        }
        c
    }

    #[inline]
    pub fn get(&self, id: &str) -> Option<&Meta> {
        self.idx.find(&self.entries, id).map(|i| &self.entries[i].meta)
    }
    #[inline]
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Meta> {
        match self.idx.find(&self.entries, id) {
            Some(i) => Some(&mut self.entries[i].meta),
            None => None,
        }
    }
    /// 新增 / 覆盖一条；新条目会追加到表尾（可能破坏默认视图顺序，调用方需把 `sorted` 置 false）
    pub fn insert(&mut self, id: String, meta: Meta) {
        if let Some(i) = self.idx.find(&self.entries, &id) {
            self.entries[i].meta = meta;
            return;
        }
        let h = mix64(fx_hash(&id));
        let i = self.entries.len();
        self.entries.push(Entry { id, meta });
        if (i + 1) * 3 > self.idx.slots.len() * 2 {
            // 负载过高：重建索引（扩容 ≈ 2 倍）
            self.idx = IdIndex::build(&self.entries);
        } else {
            self.idx.insert_hashed(h, i);
        }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 把缓存落盘。`keep` 不为空时只保留这些 id（顺手清理已不在回收站里的旧条目）。
    /// 落盘时如果 `entries` 还没按默认视图排好序，会先排好再写（下次启动免排序免索引重建）。
    /// 直接覆盖写目标文件（不经重命名/删除，避免触发本机“删除即进回收站”的拦截）。
    pub fn save(&mut self, keep: Option<&HashSet<String>>) {
        let Some(path) = cache_path() else {
            return;
        };
        if let Some(k) = keep {
            let before = self.entries.len();
            self.entries.retain(|e| k.contains(&e.id));
            if self.entries.len() != before {
                self.idx = IdIndex::build(&self.entries);
            }
        }
        if !self.sorted {
            sort_default_view(&mut self.entries);
            self.idx = IdIndex::build(&self.entries);
            self.sorted = true;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let bytes = serialize_cache(&self.entries, &self.sig);
        if let Ok(mut f) = std::fs::File::create(&path) {
            use std::io::Write;
            if f.write_all(&bytes).is_ok() {
                let _ = f.flush();
            }
        }
        self.dirty = false;
        self.last_save = Instant::now();
    }

    /// 有改动且距上次落盘超过 20 秒才写，避免频繁写几十 MB
    pub fn maybe_save(&mut self) {
        if self.dirty && self.last_save.elapsed() >= Duration::from_secs(20) {
            self.save(None);
        }
    }
}

/// 默认视图顺序：删除时间降序、id 升序（与 app::rebuild_view 的 Deleted 降序一致）
fn sort_default_view(entries: &mut [Entry]) {
    entries.sort_unstable_by(|a, b| {
        b.meta
            .time_deleted
            .cmp(&a.meta.time_deleted)
            .then_with(|| a.id.cmp(&b.id))
    });
}

// ---------------------------------------------------------------- 序列化

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_str(out: &mut Vec<u8>, s: &str) {
    put_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn serialize_cache(entries: &[Entry], sig: &[(String, u64)]) -> Vec<u8> {
    // 父目录去重
    let mut parent_idx: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    let mut parents: Vec<&str> = Vec::new();
    for e in entries {
        let p: &str = &e.meta.parent;
        if !parent_idx.contains_key(p) {
            let idx = parents.len() as u32;
            parent_idx.insert(p, idx);
            parents.push(p);
        }
    }
    let est = 16 + parents.iter().map(|p| p.len() + 4).sum::<usize>() + entries.len() * 56;
    let mut out: Vec<u8> = Vec::with_capacity(est);
    out.extend_from_slice(MAGIC_V4);
    put_u32(&mut out, sig.len() as u32);
    for (bin, mtime) in sig {
        put_str(&mut out, bin);
        put_u64(&mut out, *mtime);
    }
    put_u32(&mut out, entries.len() as u32);
    put_u32(&mut out, parents.len() as u32);
    for p in &parents {
        put_str(&mut out, p);
    }
    for e in entries {
        let m = &e.meta;
        put_str(&mut out, &e.id);
        put_str(&mut out, &m.name);
        let p: &str = &m.parent;
        put_u32(&mut out, parent_idx[p]);
        out.extend_from_slice(&m.time_deleted.to_le_bytes());
        match m.dir_stats {
            Some((b, en)) => {
                out.push(1);
                put_u64(&mut out, b);
                put_u64(&mut out, en as u64);
            }
            None => out.push(0),
        }
        out.push(if m.is_dir { 1 } else { 0 });
        put_u64(&mut out, m.size);
    }
    out
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}
impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.data.len() {
            return None;
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Some(s)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        if n > 65536 {
            return None;
        }
        let b = self.take(n)?;
        String::from_utf8(b.to_vec()).ok()
    }
}

/// 读取签名表
fn read_sig(cur: &mut Cursor) -> Option<Vec<(String, u64)>> {
    let sig_count = cur.u32()? as usize;
    if sig_count > 64 {
        return None;
    }
    let mut sig = Vec::with_capacity(sig_count);
    for _ in 0..sig_count {
        let path = cur.string()?;
        let mtime = cur.u64()?;
        sig.push((path, mtime));
    }
    Some(sig)
}

/// 解析单条记录（cursor 指向记录开头）
fn parse_one(cur: &mut Cursor, parents: &[Arc<str>], v3: bool) -> Option<Entry> {
    let id = cur.string()?;
    let name = cur.string()?;
    let pidx = cur.u32()? as usize;
    let parent = parents.get(pidx)?.clone();
    let time_deleted = cur.i64()?;
    let flag = *cur.take(1)?.first()?;
    let dir_stats = if flag != 0 {
        let b = cur.u64()?;
        let e = cur.u64()? as usize;
        Some((b, e))
    } else {
        None
    };
    let (is_dir, size) = if v3 {
        let d = *cur.take(1)?.first()?;
        let s = cur.u64()?;
        (d != 0, s)
    } else {
        // 旧版缓存没有这两项：下一次枚举时从 $R 补齐
        (false, 0)
    };
    Some(Entry {
        id,
        meta: Meta {
            name,
            parent,
            time_deleted,
            dir_stats,
            is_dir,
            size,
        },
    })
}

/// 返回 (按文件顺序的条目表, sig, 是否已按默认视图排序)。magic 不符或损坏时返回 None（按空缓存重建）
fn parse_cache(data: &[u8]) -> Option<(Vec<Entry>, Vec<(String, u64)>, bool)> {
    let mut cur = Cursor { data, pos: 0 };
    let magic = cur.take(8)?;
    let v4 = magic == MAGIC_V4;
    let v3 = v4 || magic == MAGIC_V3;
    if !v3 && magic != MAGIC_V2 {
        return None;
    }
    let sig = if v3 { read_sig(&mut cur)? } else { Vec::new() };
    let count = cur.u32()? as usize;
    let parent_count = cur.u32()? as usize;
    if count > 20_000_000 || parent_count > 5_000_000 {
        return None;
    }
    // 同名父目录在内存中共享同一段字符串（Arc<str>），条目里的 parent 只是克隆指针
    let mut parents: Vec<Arc<str>> = Vec::with_capacity(parent_count);
    for _ in 0..parent_count {
        parents.push(Arc::from(cur.string()?.as_str()));
    }
    if count == 0 {
        return Some((Vec::new(), sig, v4));
    }
    let entries_start = cur.pos;
    drop(cur);

    // 第一遍：只扫记录边界（不解码字符串、不分配），得到每条记录的起始偏移
    let mut offs: Vec<usize> = Vec::with_capacity(count + 1);
    {
        let mut p = entries_start;
        for _ in 0..count {
            let rd_u32 = |at: usize| -> Option<usize> {
                let b = data.get(at..at + 4)?;
                Some(u32::from_le_bytes(b.try_into().ok()?) as usize)
            };
            offs.push(p);
            let idl = rd_u32(p)?;
            if idl > 65536 {
                return None;
            }
            let npos = p + 4 + idl;
            let nl = rd_u32(npos)?;
            if nl > 65536 {
                return None;
            }
            let fix_start = npos + 4 + nl; // pidx(4) + time(8) + flag(1) ...
            let flag = *data.get(fix_start + 12)?;
            let mut q = fix_start + 13;
            if flag != 0 {
                q += 16;
            }
            if v3 {
                q += 1;
            }
            q += 8;
            if q > data.len() {
                return None;
            }
            p = q;
        }
        offs.push(p);
    }

    // 第二遍：按记录分块，8 线程并行解析成各自有序的 Vec<Entry>，再按块顺序拼接
    let t_parts = Instant::now();
    let threads = std::thread::available_parallelism()
        .map(|x| x.get())
        .unwrap_or(4)
        .clamp(1, 8)
        .min(count);
    let per = count.div_ceil(threads);
    let parts: Vec<Option<Vec<Entry>>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads)
            .map(|ti| {
                let lo = ti * per;
                let hi = ((ti + 1) * per).min(count);
                let slice = &data[offs[lo]..offs[hi]];
                let n = hi - lo;
                let parents = &parents;
                s.spawn(move || {
                    let mut c = Cursor { data: slice, pos: 0 };
                    let mut v: Vec<Entry> = Vec::with_capacity(n);
                    for _ in 0..n {
                        v.push(parse_one(&mut c, parents, v3)?);
                    }
                    Some(v)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    let mut parts: Vec<Vec<Entry>> = parts
        .into_iter()
        .collect::<Option<Vec<_>>>()?;
    let parts_ms = t_parts.elapsed().as_millis();
    let t_join = Instant::now();
    let entries: Vec<Entry> = if parts.len() == 1 {
        parts.pop().unwrap_or_default()
    } else {
        let mut all = Vec::with_capacity(count);
        for part in parts {
            all.extend(part);
        }
        all
    };
    if std::env::var_os("RECYCLEBIN_TRACE").is_some() {
        eprintln!(
            "[trace] cache parse: parts={}ms join={}ms threads={}",
            parts_ms,
            t_join.elapsed().as_millis(),
            threads
        );
    }
    Some((entries, sig, v4))
}
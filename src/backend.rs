//! 回收站数据层：
//! - 快速扫描（直读 `$I` 记录 / 目录枚举） + 持久化索引缓存（见 crate::index）
//! - 刷新时先把已缓存的条目立刻给界面，新条目在后台并行解析并流式回传（不阻塞界面）
//! - 还原 / 彻底删除 / 清空

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeZone};
use eframe::egui;
use trash2::TrashItem;
use trash2::os_limited;

use crate::fastdel;
use crate::i18n::{self, Key};
use crate::index::{Cache, Meta};
use crate::scan::{self, RawEntry};

#[derive(Clone)]
pub struct Item {
    /// `$R` 数据文件完整路径（也是还原 / 彻底删除用的 id）
    pub id: String,
    pub name: String,
    /// 原位置所在目录（与索引缓存共享同一段字符串）
    pub parent: Arc<str>,
    /// 删除时间（Unix 秒）
    pub time_deleted: i64,
    pub deleted: Option<DateTime<Local>>,
    pub is_dir: bool,
    /// 文件大小；文件夹为后台递归统计的大小（未算完时为 None）
    pub bytes: Option<u64>,
    /// 文件夹第一层条目数（后台统计后填充）
    pub entries: Option<usize>,
}

impl Item {
    pub fn size_bytes(&self) -> u64 {
        self.bytes.unwrap_or(0)
    }
    /// 列表「大小」列展示文本
    pub fn size_text(&self) -> String {
        if let Some(b) = self.bytes {
            human_bytes(b)
        } else if let Some(n) = self.entries {
            i18n::f(Key::ItemCount, &[&n.to_string()])
        } else if self.is_dir {
            i18n::t(Key::SizeCalculating).to_owned()
        } else {
            "—".to_owned()
        }
    }
    /// 还原 / 彻底删除时重建 trash2 条目
    pub fn to_trash(&self) -> TrashItem {
        TrashItem {
            id: OsString::from(&self.id),
            name: OsString::from(&self.name),
            original_parent: PathBuf::from(&*self.parent),
            time_deleted: self.time_deleted,
        }
    }
}

pub struct Snapshot {
    pub items: Vec<Item>,
    pub at: DateTime<Local>,
    /// `items` 是否已按默认视图顺序（删除时间降序、id 升序）排好
    pub sorted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpKind {
    Restore,
    Purge,
    Empty,
}

pub struct Outcome {
    pub kind: OpKind,
    /// 成功处理的数量
    pub success: usize,
    /// 本次操作涉及的总数量
    pub total: usize,
    /// 需要用户注意的提示（冲突 / 失败）；None 表示完全成功
    pub message: Option<String>,
    /// 操作后应恢复勾选的条目 id（冲突后剩余在回收站里的那些）
    pub keep_selected: Vec<String>,
    /// 释放的字节数（彻底删除 / 清空）
    pub freed_bytes: u64,
}

pub enum WorkerMsg {
    /// 一次刷新的「快照已就绪」：已缓存的条目立即列出，`pending` 是仍需后台解析的新条目数
    Refreshed {
        snap_gen: u64,
        result: Result<Snapshot, String>,
        pending: usize,
    },
    /// 后台解析出的新条目增量（界面收到后追加到列表）
    Indexed {
        snap_gen: u64,
        done: usize,
        total: usize,
        items: Vec<Item>,
        finished: bool,
    },
    /// 还原 / 彻底删除 / 清空 完成（界面收到后触发一次刷新）
    Done {
        snap_gen: u64,
        outcome: Outcome,
        snapshot: Option<Result<Snapshot, String>>,
    },
    /// 清空回收站进度：已处理（已删除）的条目数 / 本次总条目数
    EmptyProgress {
        done: usize,
        total: usize,
    },
    /// 后台目录大小统计的增量结果：(条目下标, 字节数, 第一层条目数)
    SizeUpdates {
        snap_gen: u64,
        updates: Vec<(usize, u64, usize)>,
    },
}

// ---------------------------------------------------------------- 状态

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| Mutex::new(Cache::load()))
}

/// 启动预热得到的现成快照：(Item 列表, 当时读到的回收站目录签名, 是否已按默认视图排好序)
static PREBUILT: Mutex<Option<(Vec<Item>, Vec<(String, u64)>, bool)>> = Mutex::new(None);

/// 预热是否完成的等待信号：main 调过 prewarm() 才会初始化；值为 true 表示预热线程已收尾
static PREWARM_DONE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

/// 窗口 / 渲染器初始化期间并行预热：提前把索引缓存读进内存，
/// 目录签名一致时顺手把 65 万条 Item 也并行构造好。
/// 这样界面第一次要列表时基本零等待（缓存已排好序时连排序都不用）。
pub fn prewarm() {
    let cell = PREWARM_DONE.get_or_init(|| (Mutex::new(false), Condvar::new()));
    std::thread::spawn(move || {
        let t = Instant::now();
        let built = (|| {
            let sig = scan::bin_signature().ok()?;
            let c = cache().lock().unwrap();
            if !c.sig.is_empty() && c.sig == sig && !c.is_empty() {
                Some((build_cache_items_parallel(&c), sig, c.sorted))
            } else {
                None
            }
        })();
        if let Some((items, sig, sorted)) = built {
            if trace_on() {
                eprintln!(
                    "[trace] prewarm: items={} sorted={} ms={}",
                    items.len(),
                    sorted,
                    t.elapsed().as_millis()
                );
            }
            *PREBUILT.lock().unwrap() = Some((items, sig, sorted));
        } else if trace_on() {
            eprintln!("[trace] prewarm: cache miss ms={}", t.elapsed().as_millis());
        }
        // 无论命中与否都要放行等待者（否则首次刷新会一直等）
        let mut done = cell.0.lock().unwrap();
        *done = true;
        cell.1.notify_all();
    });
}

static GEN: AtomicU64 = AtomicU64::new(1);
/// 当前有效的快照代数：后台解析 / 统计线程发现不一致就退出
static ACTIVE_GEN: AtomicU64 = AtomicU64::new(0);
fn next_gen() -> u64 {
    GEN.fetch_add(1, Ordering::Relaxed)
}

fn parse_workers() -> usize {
    if let Some(n) = std::env::var("RECYCLEBIN_WORKERS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
    {
        return n.clamp(1, 64);
    }
    // 实测（examples/bench_io）本机并行读小文件在 16–32 线程达到吞吐上限，32 略优
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
        .saturating_mul(2)
        .clamp(4, 32)
}

fn trace_on() -> bool {
    std::env::var_os("RECYCLEBIN_TRACE").is_some()
}

// ---------------------------------------------------------------- 文案

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0usize;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[i])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[i])
    } else {
        format!("{v:.2} {}", UNITS[i])
    }
}

fn describe_error(err: &trash2::Error) -> String {
    use trash2::Error::*;
    match err {
        RestoreCollision { path, .. } => {
            i18n::f(Key::ErrRestoreCollision, &[&path.display().to_string()])
        }
        RestoreTwins { path, .. } => {
            i18n::f(Key::ErrRestoreTwins, &[&path.display().to_string()])
        }
        CouldNotAccess { target } => i18n::f(Key::ErrCouldNotAccess, &[&target.to_string()]),
        TargetedRoot => i18n::t(Key::ErrTargetedRoot).to_owned(),
        ConvertOsString { .. } => i18n::t(Key::ErrConvertOs).to_owned(),
        Os { code, description } => i18n::f(Key::ErrOs, &[&code.to_string(), description]),
        Unknown { description } => i18n::f(Key::ErrUnknownOp, &[description]),
        other => i18n::f(Key::ErrUnknownOp, &[&other.to_string()]),
    }
}

// ---------------------------------------------------------------- 由扫描结果构造 Item

fn build_item(raw: &RawEntry, meta: &Meta) -> Item {
    let deleted = Local.timestamp_opt(meta.time_deleted, 0).single();
    let (bytes, entries) = if raw.is_dir {
        match meta.dir_stats {
            Some((b, e)) => (Some(b), Some(e)),
            None => (None, None),
        }
    } else {
        (Some(raw.size), None)
    };
    Item {
        id: raw.id.clone(),
        name: meta.name.clone(),
        parent: meta.parent.clone(),
        time_deleted: meta.time_deleted,
        deleted,
        is_dir: raw.is_dir,
        bytes,
        entries,
    }
}

/// 只凭缓存条目构造 Item（不枚举目录的快速启动路径用；is_dir / size 来自缓存）
fn build_item_meta(id: &str, meta: &Meta) -> Item {
    let deleted = Local.timestamp_opt(meta.time_deleted, 0).single();
    let (bytes, entries) = if meta.is_dir {
        match meta.dir_stats {
            Some((b, e)) => (Some(b), Some(e)),
            None => (None, None),
        }
    } else {
        (Some(meta.size), None)
    };
    Item {
        id: id.to_owned(),
        name: meta.name.clone(),
        parent: meta.parent.clone(),
        time_deleted: meta.time_deleted,
        deleted,
        is_dir: meta.is_dir,
        bytes,
        entries,
    }
}

/// 把解析结果攒下的新条目一次性写进缓存（一把锁、一次插入）
fn flush_metas(pending: &mut Vec<(String, Meta)>) {
    if pending.is_empty() {
        return;
    }
    let mut c = cache().lock().unwrap();
    for (id, m) in pending.drain(..) {
        c.insert(id, m);
    }
    c.sorted = false; // 新加入的条目按删除时间可能排在任何位置，缓存顺序不再等于默认视图
    c.dirty = true;
}

/// 快速启动：把整个缓存并行构造成 Item 列表（几十万条时比单线程省 ~0.3s）。
/// 直接按 `entries` 的顺序分块并行，结果顺序 = 缓存顺序（LSHIDX04 加载后即默认视图顺序）。
fn build_cache_items_parallel(c: &Cache) -> Vec<Item> {
    let entries = &c.entries;
    let n = entries.len();
    if n < 50_000 {
        return entries
            .iter()
            .map(|e| build_item_meta(&e.id, &e.meta))
            .collect();
    }
    let threads = std::thread::available_parallelism()
        .map(|x| x.get())
        .unwrap_or(4)
        .clamp(2, 12)
        .min(n);
    let chunk = n.div_ceil(threads);
    let parts: Vec<Vec<Item>> = std::thread::scope(|s| {
        let hs: Vec<_> = entries
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || {
                    part.iter()
                        .map(|e| build_item_meta(&e.id, &e.meta))
                        .collect::<Vec<Item>>()
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    let mut out = Vec::with_capacity(n);
    for p in parts {
        out.extend(p);
    }
    out
}

/// 枚举后由缓存命中构造列表 + 记下未命中下标 + 记下 is_dir/size 与缓存记录不一致的下标
/// （分块并行、只读查表，保持 raw 的顺序）
fn build_enumerated_parallel(raw: &[RawEntry], c: &Cache) -> (Vec<Item>, Vec<usize>, Vec<usize>) {
    let n = raw.len();
    if n < 50_000 {
        let mut items = Vec::with_capacity(n);
        let mut jobs = Vec::new();
        let mut fixes = Vec::new();
        for (i, r) in raw.iter().enumerate() {
            match c.get(&r.id) {
                Some(m) => {
                    if m.is_dir != r.is_dir || m.size != r.size {
                        fixes.push(i);
                    }
                    items.push(build_item(r, m));
                }
                None => jobs.push(i),
            }
        }
        return (items, jobs, fixes);
    }
    let threads = std::thread::available_parallelism()
        .map(|x| x.get())
        .unwrap_or(4)
        .clamp(2, 8)
        .min(n);
    let chunk = n.div_ceil(threads);
    let parts: Vec<(Vec<Item>, Vec<usize>, Vec<usize>)> = std::thread::scope(|s| {
        let hs: Vec<_> = raw
            .chunks(chunk)
            .enumerate()
            .map(|(ci, part)| {
                let base = ci * chunk;
                s.spawn(move || {
                    let mut items = Vec::with_capacity(part.len());
                    let mut miss = Vec::new();
                    let mut fixes = Vec::new();
                    for (k, r) in part.iter().enumerate() {
                        match c.get(&r.id) {
                            Some(m) => {
                                if m.is_dir != r.is_dir || m.size != r.size {
                                    fixes.push(base + k);
                                }
                                items.push(build_item(r, m));
                            }
                            None => miss.push(base + k),
                        }
                    }
                    (items, miss, fixes)
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    let mut items = Vec::with_capacity(n);
    let mut jobs = Vec::new();
    let mut fixes = Vec::new();
    for (part, miss, fix) in parts {
        items.extend(part);
        jobs.extend(miss);
        fixes.extend(fix);
    }
    (items, jobs, fixes)
}

// ---------------------------------------------------------------- 同步读取快照（测试 / 操作后）

/// 并行解析一批 `$I` 文件
fn parse_parallel(paths: &[String]) -> Vec<Option<scan::ParsedMeta>> {
    let n = paths.len();
    if n == 0 {
        return Vec::new();
    }
    let workers = parse_workers().min(n);
    let chunk = n.div_ceil(workers).max(1);
    let mut results: Vec<Vec<Option<scan::ParsedMeta>>> = Vec::new();
    std::thread::scope(|s| {
        let handles: Vec<_> = paths
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || {
                    let mut buf = Vec::new();
                    part.iter()
                        .map(|p| scan::read_meta(p, &mut buf))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for h in handles {
            if let Ok(v) = h.join() {
                results.push(v);
            }
        }
    });
    let mut out = Vec::with_capacity(n);
    for v in results {
        out.extend(v);
    }
    out
}

pub fn list_snapshot() -> Result<Snapshot, String> {
    let raw = scan::enumerate_all()?;
    let mut slots: Vec<Option<Item>> = Vec::with_capacity(raw.len());
    {
        let mut c = cache().lock().unwrap();
        for r in &raw {
            let mut fixed = false;
            let item = if let Some(m) = c.get_mut(&r.id) {
                if m.is_dir != r.is_dir || m.size != r.size {
                    m.is_dir = r.is_dir;
                    m.size = r.size;
                    fixed = true;
                }
                Some(build_item(r, m))
            } else {
                None
            };
            if fixed {
                c.dirty = true;
            }
            slots.push(item);
        }
    }
    let missing: Vec<usize> = slots
        .iter()
        .enumerate()
        .filter_map(|(i, s)| if s.is_none() { Some(i) } else { None })
        .collect();
    if !missing.is_empty() {
        let paths: Vec<String> = missing.iter().map(|&i| raw[i].i_path()).collect();
        let metas = parse_parallel(&paths);
        let mut c = cache().lock().unwrap();
        for (&i, parsed) in missing.iter().zip(metas) {
            if let Some(p) = parsed {
                let meta = Meta {
                    name: p.name,
                    parent: Arc::from(p.parent),
                    time_deleted: p.time_deleted,
                    dir_stats: None,
                    is_dir: raw[i].is_dir,
                    size: raw[i].size,
                };
                let item = build_item(&raw[i], &meta);
                c.insert(raw[i].id.clone(), meta);
                c.sorted = false;
                c.dirty = true;
                slots[i] = Some(item);
            }
        }
        c.maybe_save();
    }
    let items = slots.into_iter().flatten().collect();
    Ok(Snapshot {
        items,
        at: Local::now(),
        sorted: false,
    })
}

/// 同步补算单个目录条目的大小与第一层条目数（列表阶段不做递归统计，交给后台/按需调用）
pub fn ensure_dir_size(item: &mut Item) {
    if item.is_dir && item.bytes.is_none() {
        let vp = scan::verbatim(OsStr::new(&item.id));
        if let Some((bytes, entries)) = scan::dir_stats(Path::new(&vp)) {
            item.bytes = Some(bytes);
            item.entries = Some(entries);
        }
    }
}

// ---------------------------------------------------------------- 后台刷新（渐进式）

/// 刷新回收站列表。
/// `force = true`（手动点「刷新」）时一定完整枚举回收站目录；
/// `force = false`（启动 / 操作后自动刷新）时先看回收站目录签名：
/// 自上次落盘以来目录没变过，就直接用索引缓存出列表（不枚举、不读 `$I`）。
pub fn spawn_refresh(tx: Sender<WorkerMsg>, ctx: egui::Context, force: bool) {
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let snap_gen = next_gen();
        ACTIVE_GEN.store(snap_gen, Ordering::Relaxed);

        // 目录签名必须在枚举之前取：取早了最多多枚举一次，取晚了可能漏掉枚举期间的增删
        let sig_now = match scan::bin_signature() {
            Ok(s) => s,
            Err(e) => {
                let _ = tx.send(WorkerMsg::Refreshed {
                    snap_gen,
                    result: Err(e),
                    pending: 0,
                });
                ctx.request_repaint();
                return;
            }
        };

        // 快速路径：缓存完整 + 回收站目录自上次落盘以来没有变化 → 直接由缓存出列表
        if !force {
            // 等启动预热线程收尾：窗口初始化 ~260ms 时预热还在读缓存，
            // 直接等它交出结果，比再自己读一遍/构建一遍快得多
            if let Some((m, cv)) = PREWARM_DONE.get() {
                let mut done = m.lock().unwrap();
                while !*done {
                    done = cv.wait(done).unwrap();
                }
            }
            // 优先用启动预热线程（窗口初始化期间）已经构造好的快照
            let mut fast: Option<(Vec<Item>, bool)> = None;
            if let Some((items, sig, sorted)) = PREBUILT.lock().unwrap().take() {
                if sig == sig_now {
                    fast = Some((items, sorted));
                }
            }
            if fast.is_none() {
                let c = cache().lock().unwrap();
                if !c.sig.is_empty() && c.sig == sig_now && !c.is_empty() {
                    fast = Some((build_cache_items_parallel(&c), c.sorted));
                }
            }
            if let Some((items, sorted)) = fast {
                if trace_on() {
                    eprintln!(
                        "[trace] refresh fast-path: items={} sorted={} ms={}",
                        items.len(),
                        sorted,
                        t0.elapsed().as_millis()
                    );
                }
                let _ = tx.send(WorkerMsg::Refreshed {
                    snap_gen,
                    result: Ok(Snapshot {
                        items,
                        at: Local::now(),
                        sorted,
                    }),
                    pending: 0,
                });
                ctx.request_repaint();
                if !sorted {
                    // 旧版缓存（LSHIDX02/03）还没按默认视图顺序排好：后台顺手重写成排好序的
                    // LSHIDX04，下次启动连排序都省（不阻塞本次出列表）
                    let sig_check = sig_now.clone();
                    std::thread::spawn(move || {
                        let mut c = cache().lock().unwrap();
                        if !c.sorted && c.sig == sig_check && !c.is_empty() {
                            c.save(None);
                        }
                    });
                }
                return;
            }
        }

        let t_enum = Instant::now();
        let raw = match scan::enumerate_all() {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(WorkerMsg::Refreshed {
                    snap_gen,
                    result: Err(e),
                    pending: 0,
                });
                ctx.request_repaint();
                return;
            }
        };
        let enum_ms = t_enum.elapsed().as_millis();

        // 先用缓存里的条目立刻组成列表（并行构造），没缓存的进后台解析队列
        let (resolved, mut jobs);
        {
            let mut c = cache().lock().unwrap();
            let t_build = Instant::now();
            let (items, missing, fixes) = build_enumerated_parallel(&raw, &c);
            resolved = items;
            jobs = missing;
            if trace_on() {
                eprintln!("[trace] refresh build: ms={}", t_build.elapsed().as_millis());
            }
            let t_sync = Instant::now();
            // 目录枚举是 is_dir / size 的权威来源：绝大多数情况下与缓存一致，只需回写少量差异项
            if !fixes.is_empty() {
                for &i in &fixes {
                    let r = &raw[i];
                    if let Some(m) = c.get_mut(&r.id) {
                        m.is_dir = r.is_dir;
                        m.size = r.size;
                    }
                }
                c.dirty = true;
            }
            if trace_on() {
                eprintln!(
                    "[trace] refresh sync: ms={} fixes={}",
                    t_sync.elapsed().as_millis(),
                    fixes.len()
                );
            }
        }
        let pending = jobs.len();
        if trace_on() {
            eprintln!(
                "[trace] refresh enumerated: entries={} cached={} pending={} ms={} (enum {enum_ms}ms)",
                raw.len(),
                resolved.len(),
                pending,
                t0.elapsed().as_millis()
            );
        }
        let _ = tx.send(WorkerMsg::Refreshed {
            snap_gen,
            result: Ok(Snapshot {
                items: resolved,
                at: Local::now(),
                sorted: false,
            }),
            pending,
        });
        ctx.request_repaint();

        if pending == 0 {
            let mut c = cache().lock().unwrap();
            let sig_changed = c.sig != sig_now;
            if sig_changed {
                c.sig = sig_now;
                c.dirty = true;
            }
            if sig_changed || c.len() > raw.len() + 16 {
                // 回收站里已有条目被删掉：顺手裁掉缓存里的过期记录
                let keep: HashSet<String> = raw.iter().map(|r| r.id.clone()).collect();
                c.save(Some(&keep));
            } else {
                c.maybe_save();
            }
            return;
        }

        // 新条目按删除时间从新到旧解析：界面最上面（最新的）最先补齐
        jobs.sort_by(|&a, &b| {
            raw[b]
                .deleted_unix
                .cmp(&raw[a].deleted_unix)
                .then_with(|| raw[a].id.cmp(&raw[b].id))
        });

        let cursor = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        let workers = parse_workers().min(pending);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut batch: Vec<Item> = Vec::new();
                    // 解析结果先攒在本地，随 Indexed 批次一起一次性写进缓存（少抢锁）
                    let mut pending_metas: Vec<(String, Meta)> = Vec::new();
                    let mut last_flush = Instant::now();
                    loop {
                        if ACTIVE_GEN.load(Ordering::Relaxed) != snap_gen {
                            flush_metas(&mut pending_metas);
                            return;
                        }
                        let k = cursor.fetch_add(1, Ordering::Relaxed);
                        if k >= jobs.len() {
                            break;
                        }
                        let r = &raw[jobs[k]];
                        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                        let i_path = r.i_path();
                        if let Some(p) = scan::read_meta(&i_path, &mut buf) {
                            let meta = Meta {
                                name: p.name,
                                parent: Arc::from(p.parent),
                                time_deleted: p.time_deleted,
                                dir_stats: None,
                                is_dir: r.is_dir,
                                size: r.size,
                            };
                            let item = build_item(r, &meta);
                            pending_metas.push((r.id.clone(), meta));
                            batch.push(item);
                        }
                        if batch.len() >= 24 || last_flush.elapsed() >= Duration::from_millis(120) {
                            flush_metas(&mut pending_metas);
                            let _ = tx.send(WorkerMsg::Indexed {
                                snap_gen,
                                done: d,
                                total: pending,
                                items: std::mem::take(&mut batch),
                                finished: false,
                            });
                            ctx.request_repaint();
                            last_flush = Instant::now();
                        }
                        if d % 2048 == 0 {
                            flush_metas(&mut pending_metas);
                            cache().lock().unwrap().maybe_save();
                        }
                    }
                    flush_metas(&mut pending_metas);
                    if !batch.is_empty() {
                        let d = done.load(Ordering::Relaxed);
                        let _ = tx.send(WorkerMsg::Indexed {
                            snap_gen,
                            done: d,
                            total: pending,
                            items: batch,
                            finished: false,
                        });
                        ctx.request_repaint();
                    }
                });
            }
        });

        // 全部解析完（且没有被新一轮刷新取代）：落盘缓存（带上目录签名）并通知界面收尾
        if ACTIVE_GEN.load(Ordering::Relaxed) == snap_gen {
            {
                let mut c = cache().lock().unwrap();
                c.sig = sig_now;
                let keep: HashSet<String> = raw.iter().map(|r| r.id.clone()).collect();
                c.save(Some(&keep));
            }
            let _ = tx.send(WorkerMsg::Indexed {
                snap_gen,
                done: pending,
                total: pending,
                items: Vec::new(),
                finished: true,
            });
            ctx.request_repaint();
        }
    });
}

/// 后台并行统计目录大小：每个目录一个任务，算完一批就回传给界面增量刷新。
/// `cancel` 置位后旧任务尽快退出。
pub fn spawn_size_scan(
    tx: Sender<WorkerMsg>,
    ctx: egui::Context,
    snap_gen: u64,
    jobs: Vec<(usize, String, PathBuf)>,
    cancel: Arc<AtomicBool>,
) {
    if jobs.is_empty() {
        return;
    }
    let jobs = Arc::new(jobs);
    let cursor = Arc::new(AtomicUsize::new(0));
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8);
    for _ in 0..workers {
        let tx = tx.clone();
        let ctx = ctx.clone();
        let jobs = jobs.clone();
        let cursor = cursor.clone();
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            let mut batch: Vec<(usize, u64, usize)> = Vec::with_capacity(32);
            let mut last_flush = Instant::now();
            loop {
                if cancel.load(Ordering::Relaxed) {
                    cache().lock().unwrap().maybe_save();
                    return;
                }
                let i = cursor.fetch_add(1, Ordering::Relaxed);
                let Some((idx, id, path)) = jobs.get(i) else {
                    break;
                };
                if let Some((bytes, entries)) = scan::dir_stats(path) {
                    batch.push((*idx, bytes, entries));
                    let mut c = cache().lock().unwrap();
                    if let Some(m) = c.get_mut(id) {
                        if m.dir_stats.is_none() {
                            m.dir_stats = Some((bytes, entries));
                            c.dirty = true;
                        }
                    }
                }
                if batch.len() >= 32 || last_flush.elapsed() >= Duration::from_millis(120) {
                    let _ = tx.send(WorkerMsg::SizeUpdates {
                        snap_gen,
                        updates: std::mem::take(&mut batch),
                    });
                    ctx.request_repaint();
                    last_flush = Instant::now();
                    cache().lock().unwrap().maybe_save();
                }
            }
            if !batch.is_empty() {
                let _ = tx.send(WorkerMsg::SizeUpdates {
                    snap_gen,
                    updates: batch,
                });
                ctx.request_repaint();
            }
            // 所有目录任务都被领走后，收尾的线程把仍有改动的缓存落盘
            let mut c = cache().lock().unwrap();
            if c.dirty && cursor.load(Ordering::Relaxed) >= jobs.len() {
                c.save(None);
            } else {
                c.maybe_save();
            }
        });
    }
}

// ---------------------------------------------------------------- 还原

pub fn spawn_restore(tx: Sender<WorkerMsg>, ctx: egui::Context, items: Vec<Item>) {
    std::thread::spawn(move || {
        let outcome = do_restore_inner(items);
        let snap_gen = next_gen();
        ACTIVE_GEN.store(snap_gen, Ordering::Relaxed);
        let _ = tx.send(WorkerMsg::Done {
            snap_gen,
            outcome,
            snapshot: None,
        });
        ctx.request_repaint();
    });
}

/// 等待这些 `$R` 数据文件消失（还原 / 删除后可能稍有延迟）
fn settle_ids_until_gone(ids: &[String], timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        let all_gone = ids
            .iter()
            .all(|id| Path::new(id).symlink_metadata().is_err());
        if all_gone {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn do_restore_inner(items: Vec<Item>) -> Outcome {
    let total = items.len();
    let mut outcome = Outcome {
        kind: OpKind::Restore,
        success: total,
        total,
        message: None,
        keep_selected: Vec::new(),
        freed_bytes: 0,
    };

    let trashes: Vec<TrashItem> = items.iter().map(|i| i.to_trash()).collect();
    let refs: Vec<&TrashItem> = trashes.iter().collect();
    match os_limited::restore_all_by_ref(refs) {
        Ok(()) => {}
        Err(trash2::Error::RestoreCollision {
            path,
            remaining_items,
        }) => {
            let done = total.saturating_sub(remaining_items.len());
            outcome.success = done;
            outcome.keep_selected = remaining_items
                .iter()
                .map(|t| t.id.to_string_lossy().to_string())
                .collect();
            let args = [
                path.display().to_string(),
                done.to_string(),
                remaining_items.len().to_string(),
            ];
            outcome.message = Some(i18n::f(
                Key::RestoreCollisionMsg,
                &[&args[0], &args[1], &args[2]],
            ));
        }
        Err(trash2::Error::RestoreTwins {
            path,
            items: twins,
        }) => {
            outcome.success = 0;
            outcome.keep_selected = items.iter().map(|i| i.id.clone()).collect();
            let count_s = twins.len().to_string();
            let path_s = path.display().to_string();
            outcome.message = Some(i18n::f(Key::RestoreTwinsMsg, &[&count_s, &path_s]));
        }
        Err(e) => {
            outcome.success = 0;
            outcome.keep_selected = items.iter().map(|i| i.id.clone()).collect();
            let detail = describe_error(&e);
            outcome.message = Some(i18n::f(Key::RestoreErrorMsg, &[&detail]));
        }
    }

    let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    settle_ids_until_gone(&ids, Duration::from_millis(2500));
    outcome
}

/// 同步执行还原并重新读取快照（供集成测试 / 命令行探针使用）
pub fn do_restore(items: Vec<Item>) -> (Outcome, Result<Snapshot, String>) {
    let out = do_restore_inner(items);
    (out, list_snapshot())
}

// ---------------------------------------------------------------- 彻底删除

pub fn spawn_purge(tx: Sender<WorkerMsg>, ctx: egui::Context, items: Vec<Item>) {
    std::thread::spawn(move || {
        let outcome = do_purge_inner(items);
        let snap_gen = next_gen();
        ACTIVE_GEN.store(snap_gen, Ordering::Relaxed);
        let _ = tx.send(WorkerMsg::Done {
            snap_gen,
            outcome,
            snapshot: None,
        });
        ctx.request_repaint();
    });
}

/// 回收站里 $R 数据文件对应的 $I 记录路径
fn sibling_record(payload: &Path) -> Option<PathBuf> {
    let name = payload.file_name()?.to_string_lossy();
    let rest = name.strip_prefix("$R")?;
    Some(payload.with_file_name(format!("$I{rest}")))
}

fn io_reason(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => i18n::t(Key::ErrAccessDenied).to_owned(),
        _ => e.to_string(),
    }
}

fn clear_readonly(p: &Path) {
    if let Ok(md) = std::fs::symlink_metadata(p) {
        let mut perms = md.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(p, perms);
        }
    }
}

fn remove_file_force(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            clear_readonly(p);
            std::fs::remove_file(p)
        }
        Err(e) => Err(e),
    }
}

fn remove_dir_tree(dir: &Path) -> std::io::Result<()> {
    clear_readonly(dir);
    match std::fs::read_dir(dir) {
        Ok(rd) => {
            for entry in rd {
                let entry = entry?;
                let path = entry.path();
                let md = std::fs::symlink_metadata(&path)?;
                if md.is_dir() {
                    // 重解析点（符号链接 / 联接）只删链接本身，不跟进去
                    if is_reparse(&md) {
                        let _ = std::fs::remove_dir(&path);
                    } else {
                        remove_dir_tree(&path)?;
                    }
                } else {
                    remove_file_force(&path)?;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            clear_readonly(dir);
            std::fs::remove_dir(dir)
        }
        Err(e) => Err(e),
    }
}

fn is_reparse(md: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & 0x400 != 0
}

/// 直接按路径删除回收站里的 `$R` 数据（文件 / 目录树）。已不存在也算成功。
fn purge_path_direct(payload: &Path) -> Result<(), String> {
    let md = match std::fs::symlink_metadata(payload) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_reason(&e)),
    };
    let r = if md.is_dir() && is_reparse(&md) {
        // 顶层就是符号链接 / 联接：只删链接本身
        std::fs::remove_dir(payload)
    } else if md.is_dir() {
        remove_dir_tree(payload)
    } else {
        remove_file_force(payload)
    };
    r.map_err(|e| io_reason(&e))
}

/// 彻底删除单个回收站条目。
/// 优先直接删文件系统（最快；批量时避免逐项 Shell 调用），
/// 失败时退回 Shell 的 IFileOperation，并确认数据确实已消失。
fn purge_one(t: &TrashItem) -> Result<(), String> {
    let payload = Path::new(&t.id);
    let record = sibling_record(payload);

    // 1) 直接删 $R（含只读属性处理）
    match purge_path_direct(payload) {
        Ok(()) => {
            if let Some(rec) = &record {
                let _ = std::fs::remove_file(rec);
            }
            Ok(())
        }
        Err(direct_msg) => {
            // 2) 退回 Shell
            if os_limited::purge_all([t]).is_ok() && payload.symlink_metadata().is_err() {
                return Ok(());
            }
            if payload.symlink_metadata().is_err() {
                if let Some(rec) = &record {
                    let _ = std::fs::remove_file(rec);
                }
                return Ok(());
            }
            Err(direct_msg)
        }
    }
}


fn do_purge_inner(items: Vec<Item>) -> Outcome {
    let total = items.len();
    let mut outcome = Outcome {
        kind: OpKind::Purge,
        success: total,
        total,
        message: None,
        keep_selected: Vec::new(),
        freed_bytes: 0,
    };

    let trashes: Vec<TrashItem> = items.iter().map(|i| i.to_trash()).collect();
    // 极速并行删除：每个文件一次 DeleteFileW、目录树迭代 DFS；只有失败的少数条目才退回 Shell 兜底
    let paths: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    let rep = fastdel::delete_paths(&paths, fastdel::default_workers());
    let mut errors: Vec<(String, String)> = Vec::new();
    for (idx, _code) in rep.failures {
        if let Err(msg) = purge_one(&trashes[idx]) {
            errors.push((trashes[idx].name.to_string_lossy().to_string(), msg));
        }
    }
    errors.sort_by(|a, b| a.0.cmp(&b.0));

    let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    settle_ids_until_gone(&ids, Duration::from_millis(4000));

    let left: Vec<&Item> = items
        .iter()
        .filter(|i| Path::new(&i.id).symlink_metadata().is_ok())
        .collect();
    let gone: Vec<&Item> = items
        .iter()
        .filter(|i| Path::new(&i.id).symlink_metadata().is_err())
        .collect();
    outcome.success = gone.len();
    outcome.freed_bytes = gone.iter().map(|i| i.size_bytes()).sum();
    if !left.is_empty() {
        let freed = human_bytes(outcome.freed_bytes);
        let mut msg = i18n::f(
            Key::PurgePartialMsg,
            &[
                &left.len().to_string(),
                &outcome.success.to_string(),
                &freed,
            ],
        );
        if !errors.is_empty() {
            msg.push_str(i18n::t(Key::FailureReasonsHeader));
            for (name, reason) in errors.iter().take(3) {
                msg.push_str(&i18n::f(Key::ErrorBullet, &[name, reason]));
            }
            if errors.len() > 3 {
                msg.push_str(&i18n::f(Key::ErrorMore, &[&errors.len().to_string()]));
            }
        }
        msg.push_str(i18n::t(Key::PurgeKeepSelectedNote));
        outcome.message = Some(msg);
        outcome.keep_selected = left.iter().map(|i| i.id.clone()).collect();
    }
    outcome
}

/// 同步执行彻底删除并重新读取快照（供集成测试 / 命令行探针使用）
pub fn do_purge(items: Vec<Item>) -> (Outcome, Result<Snapshot, String>) {
    let out = do_purge_inner(items);
    (out, list_snapshot())
}

// ---------------------------------------------------------------- 清空

pub fn spawn_empty(
    tx: Sender<WorkerMsg>,
    ctx: egui::Context,
    total_items: usize,
    total_bytes: u64,
) {
    std::thread::spawn(move || {
        // 进度节流：最多每 ~120 ms 发一条进度消息
        let base = Instant::now();
        let last_ms = AtomicU64::new(0);
        let tx_p = tx.clone();
        let ctx_p = ctx.clone();
        let cb = move |done: usize, total: usize| {
            let now = base.elapsed().as_millis() as u64;
            let prev = last_ms.load(Ordering::Relaxed);
            if now.saturating_sub(prev) >= 120
                && last_ms
                    .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                let _ = tx_p.send(WorkerMsg::EmptyProgress { done, total });
                ctx_p.request_repaint();
            }
        };
        let outcome = do_empty_inner(total_items, total_bytes, Some(&cb), true);
        let snap_gen = next_gen();
        ACTIVE_GEN.store(snap_gen, Ordering::Relaxed);
        let _ = tx.send(WorkerMsg::Done {
            snap_gen,
            outcome,
            snapshot: None,
        });
        ctx.request_repaint();
    });
}


fn do_empty_inner(
    total_items: usize,
    total_bytes: u64,
    progress: Option<&(dyn Fn(usize, usize) + Sync)>,
    defer_records: bool,
) -> Outcome {
    let mut outcome = Outcome {
        kind: OpKind::Empty,
        success: 0,
        total: total_items,
        message: None,
        keep_selected: Vec::new(),
        freed_bytes: 0,
    };

    let bins = match scan::bin_dirs() {
        Ok(b) => b,
        Err(e) => {
            outcome.total = 0;
            outcome.message = Some(i18n::f(Key::ErrEmptyEnumerate, &[&e]));
            return outcome;
        }
    };
    if bins.is_empty() {
        outcome.total = 0;
        outcome.success = 0;
        return outcome;
    }

    // 极速清空：只按名字配对 $R / $I（不解析 $I、不建 TrashItem），工作线程直接
    // DeleteFileW / 迭代目录树；枚举与删除耗时见 RECYCLEBIN_TRACE 的 fastdel trace。
    // 界面流程（defer_records=true）：阻塞阶段只删占空间的 $R 载荷，$I 记录交给后台线程；
    // 测试 / 探针（false）：连 $I 一起同步删完再返回。
    let (report, _cleanup) = if defer_records {
        fastdel::empty_bins_deferred(&bins, fastdel::default_workers(), progress)
    } else {
        (
            fastdel::empty_bins(&bins, fastdel::default_workers(), progress),
            None,
        )
    };
    outcome.total = report.payloads;
    outcome.success = report.payloads;
    outcome.freed_bytes = total_bytes;

    // 极少数快速路径失败的条目：走旧版 Shell 兜底（只读/占用/权限异常等），仍失败才计入错误
    let mut errors: Vec<(String, String)> = Vec::new();
    for (full, _code) in &report.failures {
        let p = Path::new(full);
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let t = TrashItem {
            id: OsString::from(full.as_str()),
            name: OsString::from(&name),
            original_parent: PathBuf::new(),
            time_deleted: 0,
        };
        if let Err(msg) = purge_one(&t) {
            errors.push((name, msg));
        }
    }
    errors.sort_by(|a, b| a.0.cmp(&b.0));

    // 确认结果：先按名字极速清点剩余 $R（空目录几乎零成本，不再跑完整 enumerate_all）：
    // - 0 → 全部清空，直接完成；
    // - 有残留且没有已知失败 → 可能落盘 / 过滤驱动延迟：最多等 1.5 秒，期间重试完整枚举；
    // - 有残留且已有失败 → 直接完整枚举一次，用剩余条目算释放字节与提示。
    let had_failures = !errors.is_empty();
    let after: Result<Vec<RawEntry>, String> = match scan::count_raw_items() {
        Ok(0) => Ok(Vec::new()),
        Ok(_) if had_failures => scan::enumerate_all(),
        Ok(_) => {
            let start = Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(120));
                match scan::enumerate_all() {
                    Ok(v) if v.is_empty() || start.elapsed() >= Duration::from_millis(1500) => {
                        break Ok(v)
                    }
                    Ok(_) => continue,
                    Err(e) => break Err(e),
                }
            }
        }
        Err(e) => Err(e),
    };

    match &after {
        Ok(v) => {
            let left = v.len();
            if left == 0 {
                outcome.success = outcome.total;
                outcome.freed_bytes = total_bytes;
            } else {
                outcome.success = outcome.total.saturating_sub(left);
                let left_bytes: u64 = {
                    let c = cache().lock().unwrap();
                    v.iter()
                        .map(|r| {
                            if r.is_dir {
                                c.get(&r.id).and_then(|m| m.dir_stats)
                                    .map(|(b, _)| b)
                                    .unwrap_or(0)
                            } else {
                                r.size
                            }
                        })
                        .sum()
                };
                outcome.freed_bytes = total_bytes.saturating_sub(left_bytes);
                let left_s = left.to_string();
                let mut msg = if outcome.success == 0 {
                    i18n::f(Key::ErrEmptyNoneDeleted, &[&left_s])
                } else {
                    let freed = human_bytes(outcome.freed_bytes);
                    i18n::f(
                        Key::EmptyPartialMsg,
                        &[&outcome.success.to_string(), &freed, &left_s],
                    )
                };
                if !errors.is_empty() {
                    msg.push_str(i18n::t(Key::FailureReasonsHeader));
                    for (name, reason) in errors.iter().take(3) {
                        msg.push_str(&i18n::f(Key::ErrorBullet, &[name, reason]));
                    }
                    if errors.len() > 3 {
                        msg.push_str(&i18n::f(Key::ErrorMore, &[&errors.len().to_string()]));
                    }
                }
                outcome.message = Some(msg);
            }
        }
        Err(e) => {
            outcome.message = Some(i18n::f(Key::ErrEmptyRefresh, &[&e]));
        }
    }
    outcome
}

/// 同步清空回收站并重新读取快照（供集成测试 / 命令行探针使用）
pub fn do_empty(total_items: usize, total_bytes: u64) -> (Outcome, Result<Snapshot, String>) {
    let out = do_empty_inner(total_items, total_bytes, None, false);
    (out, list_snapshot())
}

/// 启动自检：后台清理上一轮清空被中途关闭 / 异常退出遗留的孤儿 `$I` 记录。
/// 只删除没有配对 `$R` 的 `$I`，仍可还原的条目一律不动；不阻塞界面启动。
pub fn spawn_orphan_cleanup(ctx: egui::Context) {
    std::thread::spawn(move || {
        let bins = match scan::bin_dirs() {
            Ok(b) if !b.is_empty() => b,
            _ => return,
        };
        let stats = fastdel::clean_orphans(&bins, fastdel::default_workers());
        if stats.records > 0 || stats.failures > 0 || stats.skipped > 0 {
            if trace_on() {
                eprintln!(
                    "[trace] orphan cleanup: records={} skipped={} fail={} ms={}",
                    stats.records, stats.skipped, stats.failures, stats.ms
                );
            }
            ctx.request_repaint();
        }
    });
}
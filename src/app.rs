//! 主界面：回收站

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Frame, Id, Layout, Margin, Modal, Order,
    Rect, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, TextStyle, TextWrapMode, Ui,
    UiBuilder, WidgetText, pos2, vec2,
};

use crate::backend::{self, Item, OpKind, Outcome, Snapshot, WorkerMsg, human_bytes};
use crate::i18n::{self, Key};
use crate::theme::{self, *};
use crate::widgets::{self, BtnPalette};

const PAGE_PAD: f32 = 22.0;
const HEADER_H: f32 = 42.0;
const ROW_H: f32 = 44.0;
const CHECK_W: f32 = 46.0;
const TIME_W: f32 = 150.0;
const SCROLL_GUTTER: f32 = 14.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Path,
    Deleted,
    Size,
}

enum Dialog {
    ConfirmPurge {
        ids: HashSet<String>,
        count: usize,
        size_text: Option<String>,
    },
    ConfirmEmpty {
        /// 已知可清空的数量（后台仍在解析新条目时为 None，界面不显示数量）
        count: Option<usize>,
        size_text: Option<String>,
    },
    Notice {
        title: String,
        message: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Success,
    Info,
    #[allow(dead_code)]
    Warning,
    Error,
}

struct Toast {
    text: String,
    kind: ToastKind,
    born: Instant,
    ttl: Duration,
}

enum RowAction {
    Sort(SortKey),
    ToggleAll(bool),
    Click {
        id: String,
        idx: usize,
        ctrl: bool,
        shift: bool,
        on_checkbox: bool,
    },
    RestoreOne(String),
    PurgeOne(String),
    OpenParent(String),
    ClearSearch,
}

#[derive(Clone, Copy)]
struct Columns {
    left: f32,
    check_cx: f32,
    name_x0: f32,
    name_x1: f32,
    path_x0: f32,
    path_x1: f32,
    time_x0: f32,
    time_x1: f32,
    size_x0: f32,
    size_x1: f32,
}

impl Columns {
    fn new(left: f32, right: f32) -> Self {
        let w = (right - left).max(320.0);
        let check_cx = left + 24.0;
        let name_x0 = left + 46.0;
        let name_w = (w * 0.27).clamp(170.0, 290.0);
        let name_x1 = name_x0 + 26.0 + name_w;
        let size_x1 = right - 10.0;
        let size_x0 = size_x1 - 92.0;
        let time_x1 = size_x0 - 12.0;
        let time_x0 = time_x1 - TIME_W;
        let path_x0 = name_x1 + 8.0;
        let path_x1 = (time_x0 - 12.0).max(path_x0 + 60.0);
        Self {
            left,
            check_cx,
            name_x0,
            name_x1,
            path_x0,
            path_x1,
            time_x0,
            time_x1,
            size_x0,
            size_x1,
        }
    }
}

pub struct RecycleApp {
    ctx: egui::Context,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    items: Vec<Item>,
    view: Vec<usize>,
    selected: HashSet<String>,
    anchor: Option<usize>,
    query: String,
    sort_key: SortKey,
    sort_asc: bool,
    refreshed_at: Option<DateTime<Local>>,
    loading: bool,
    busy: Option<OpKind>,
    /// 清空回收站进度：(已清理条目, 总条目)
    empty_progress: Option<(usize, usize)>,
    dialog: Option<Dialog>,
    toast: Option<Toast>,
    focus_search_next: bool,
    /// 快照代数：后台目录大小统计 / 增量解析只接受当前这一代的结果
    snap_gen: u64,
    /// 当前这一代目录大小统计的取消令牌
    size_scan: Option<Arc<AtomicBool>>,
    /// 按大小排序时，后台增量更新触发重排的最小间隔
    size_resort_at: Instant,
    /// 后台是否仍在解析新条目的 `$I` 记录
    indexing: bool,
    index_done: usize,
    index_total: usize,
    /// 增量解析期间，列表重排的最小时间间隔
    last_index_rebuild: Instant,
    /// 后台解析新条目期间暂缓的目录大小统计任务（解析完再跑，避免抢磁盘 I/O）
    deferred_size_jobs: Vec<(usize, String, PathBuf)>,
}

impl RecycleApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        trace_now("app new enter");
        theme::install(&cc.egui_ctx);
        trace_now("app new themed");
        let (tx, rx) = channel();
        let ctx = cc.egui_ctx.clone();
        backend::spawn_refresh(tx.clone(), ctx.clone(), false);
        backend::spawn_orphan_cleanup(ctx.clone());
        Self {
            ctx,
            tx,
            rx,
            items: Vec::new(),
            view: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            query: String::new(),
            sort_key: SortKey::Deleted,
            sort_asc: false,
            refreshed_at: None,
            loading: true,
            busy: None,
            empty_progress: None,
            dialog: None,
            toast: None,
            focus_search_next: false,
            snap_gen: 0,
            size_scan: None,
            size_resort_at: Instant::now() - Duration::from_secs(5),
            indexing: false,
            index_done: 0,
            index_total: 0,
            last_index_rebuild: Instant::now(),
            deferred_size_jobs: Vec::new(),
        }
    }

    // ------------------------------------------------------------ 数据辅助

    fn total_bytes(&self) -> u64 {
        self.items.iter().map(|i| i.size_bytes()).sum()
    }

    fn selected_items(&self) -> Vec<Item> {
        self.items
            .iter()
            .filter(|i| self.selected.contains(&i.id))
            .cloned()
            .collect()
    }

    fn rebuild_view(&mut self) {
        let q = self.query.trim().to_lowercase();
        let mut v: Vec<usize> = (0..self.items.len())
            .filter(|&i| {
                let it = &self.items[i];
                if q.is_empty() {
                    true
                } else {
                    contains_ci(&it.name, &q) || contains_ci(&it.parent, &q)
                }
            })
            .collect();
        let key = self.sort_key;
        let asc = self.sort_asc;
        let items = &self.items;
        // id 兜底保证全序，用不稳定排序即可（比稳定排序快约 40%）
        v.sort_unstable_by(|&a, &b| {
            let ia = &items[a];
            let ib = &items[b];
            let ord = match key {
                SortKey::Name => cmp_ci(&ia.name, &ib.name),
                SortKey::Path => cmp_ci(&ia.parent, &ib.parent).then_with(|| cmp_ci(&ia.name, &ib.name)),
                SortKey::Deleted => ia.deleted.cmp(&ib.deleted),
                SortKey::Size => size_key(ia).cmp(&size_key(ib)),
            };
            let ord = if asc { ord } else { ord.reverse() };
            ord.then_with(|| ia.id.cmp(&ib.id))
        });
        self.view = v;
    }

    fn apply_snapshot(&mut self, snap: Snapshot, snap_gen: u64) {
        if let Some(c) = self.size_scan.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.snap_gen = snap_gen;
        let Snapshot {
            items,
            at,
            sorted: snap_sorted,
        } = snap;
        self.items = items;
        self.refreshed_at = Some(at);
        if !self.selected.is_empty() {
            let existing: HashSet<&str> = self.items.iter().map(|i| i.id.as_str()).collect();
            self.selected.retain(|id| existing.contains(id.as_str()));
        }
        self.anchor = None;

        // 上一代暂缓的目录大小任务对应的下标已经失效
        self.deferred_size_jobs.clear();

        // 目录大小：缓存里有（已算过）的快照自带；没算过的交给后台并行统计（不阻塞列表显示）
        let jobs: Vec<(usize, String, PathBuf)> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.is_dir && it.bytes.is_none())
            .map(|(idx, it)| (idx, it.id.clone(), PathBuf::from(&it.id)))
            .collect();
        if !jobs.is_empty() {
            if self.indexing {
                // 后台还在解析新条目的 $I：大小统计先排队，等解析完再跑
                self.deferred_size_jobs = jobs;
            } else {
                let cancel = Arc::new(AtomicBool::new(false));
                self.size_scan = Some(cancel.clone());
                backend::spawn_size_scan(self.tx.clone(), self.ctx.clone(), self.snap_gen, jobs, cancel);
            }
        }
        // 默认视图（无搜索、按删除时间降序）且快照已按同一顺序排好：直接 0..n，不用再排 65 万个下标
        let default_view = self.query.trim().is_empty()
            && self.sort_key == SortKey::Deleted
            && !self.sort_asc;
        if snap_sorted && default_view {
            self.view = (0..self.items.len()).collect();
        } else {
            self.rebuild_view();
        }
    }

    /// 把后台解析期间暂缓的目录大小统计任务交出去（解析已经结束才真正启动）
    fn flush_deferred_size_jobs(&mut self) {
        if self.indexing || self.deferred_size_jobs.is_empty() {
            return;
        }
        let jobs = std::mem::take(&mut self.deferred_size_jobs);
        if self.size_scan.is_none() {
            self.size_scan = Some(Arc::new(AtomicBool::new(false)));
        }
        let cancel = self.size_scan.as_ref().unwrap().clone();
        backend::spawn_size_scan(self.tx.clone(), self.ctx.clone(), self.snap_gen, jobs, cancel);
    }

    fn set_toast(&mut self, kind: ToastKind, text: String) {
        let ttl = match kind {
            ToastKind::Success | ToastKind::Info => Duration::from_millis(3600),
            ToastKind::Warning => Duration::from_millis(5200),
            ToastKind::Error => Duration::from_millis(6000),
        };
        self.toast = Some(Toast {
            text,
            kind,
            born: Instant::now(),
            ttl,
        });
    }

    // ------------------------------------------------------------ 后台操作

    fn start_refresh(&mut self) {
        if self.loading || self.busy.is_some() {
            return;
        }
        self.loading = true;
        backend::spawn_refresh(self.tx.clone(), self.ctx.clone(), true);
    }

    fn start_restore(&mut self, items: Vec<Item>) {
        if items.is_empty() || self.busy.is_some() {
            return;
        }
        self.toast = None;
        self.busy = Some(OpKind::Restore);
        backend::spawn_restore(self.tx.clone(), self.ctx.clone(), items);
    }

    fn start_purge(&mut self, ids: &HashSet<String>) {
        if self.busy.is_some() {
            return;
        }
        let items: Vec<Item> = self
            .items
            .iter()
            .filter(|i| ids.contains(&i.id))
            .cloned()
            .collect();
        if items.is_empty() {
            return;
        }
        self.toast = None;
        self.busy = Some(OpKind::Purge);
        backend::spawn_purge(self.tx.clone(), self.ctx.clone(), items);
    }

    fn start_empty(&mut self) {
        if self.busy.is_some() || self.items.is_empty() {
            return;
        }
        self.toast = None;
        self.busy = Some(OpKind::Empty);
        self.empty_progress = None;
        backend::spawn_empty(
            self.tx.clone(),
            self.ctx.clone(),
            self.items.len(),
            self.total_bytes(),
        );
    }

    fn open_confirm_purge(&mut self) {
        let items = self.selected_items();
        if items.is_empty() {
            return;
        }
        let known = items.iter().any(|i| i.bytes.is_some());
        let bytes: u64 = items.iter().map(|i| i.size_bytes()).sum();
        let ids: HashSet<String> = items.iter().map(|i| i.id.clone()).collect();
        self.dialog = Some(Dialog::ConfirmPurge {
            count: items.len(),
            ids,
            size_text: if known { Some(human_bytes(bytes)) } else { None },
        });
    }

    fn handle_msg(&mut self, msg: WorkerMsg) {
        match msg {
            WorkerMsg::Refreshed {
                snap_gen,
                result,
                pending,
            } => {
                self.loading = false;
                match result {
                    Ok(snap) => {
                        self.index_total = pending;
                        self.index_done = 0;
                        self.indexing = pending > 0;
                        self.last_index_rebuild = Instant::now();
                        self.apply_snapshot(snap, snap_gen);
                        if self.indexing {
                            self.ctx.request_repaint_after(Duration::from_millis(200));
                        }
                    }
                    Err(e) => {
                        self.indexing = false;
                        self.set_toast(ToastKind::Error, i18n::f(Key::ErrReadBin, &[&e]));
                    }
                }
            }
            WorkerMsg::Indexed {
                snap_gen,
                done,
                total,
                items,
                finished,
            } => {
                if snap_gen != self.snap_gen {
                    return;
                }
                self.index_done = self.index_done.max(done);
                self.index_total = total;
                if !items.is_empty() {
                    let base = self.items.len();
                    // 新解析出的目录：大小交给后台统计（与当前这一代共用取消令牌）
                    let mut jobs: Vec<(usize, String, PathBuf)> = Vec::new();
                    for (k, it) in items.iter().enumerate() {
                        if it.is_dir && it.bytes.is_none() {
                            jobs.push((base + k, it.id.clone(), PathBuf::from(&it.id)));
                        }
                    }
                    self.items.extend(items);
                    if !jobs.is_empty() {
                        if self.indexing {
                            // 后台还在解析新条目：目录大小统计先排队，等解析完再跑，避免抢磁盘 I/O
                            self.deferred_size_jobs.extend(jobs);
                        } else {
                            if self.size_scan.is_none() {
                                self.size_scan = Some(Arc::new(AtomicBool::new(false)));
                            }
                            let cancel = self.size_scan.as_ref().unwrap().clone();
                            backend::spawn_size_scan(
                                self.tx.clone(),
                                self.ctx.clone(),
                                snap_gen,
                                jobs,
                                cancel,
                            );
                        }
                    }
                }
                if finished {
                    self.indexing = false;
                    self.rebuild_view();
                    self.flush_deferred_size_jobs();
                    // 收尾这一帧必须重绘：否则底栏“正在解析…”会停留到下一次鼠标/键盘输入
                    self.ctx.request_repaint();
                    self.request_repaint_if_needed();
                } else {
                    let due = self.last_index_rebuild.elapsed() >= self.index_rebuild_interval();
                    if due {
                        self.last_index_rebuild = Instant::now();
                        self.rebuild_view();
                    }
                    if self.indexing {
                        let wait = self
                            .index_rebuild_interval()
                            .saturating_sub(self.last_index_rebuild.elapsed())
                            .max(Duration::from_millis(80));
                        self.ctx.request_repaint_after(wait);
                    }
                }
            }
            WorkerMsg::Done {
                snap_gen,
                outcome,
                snapshot,
            } => {
                self.busy = None;
                self.empty_progress = None;
                match snapshot {
                    Some(Ok(snap)) => {
                        self.indexing = false;
                        self.apply_snapshot(snap, snap_gen);
                    }
                    Some(Err(e)) => {
                        self.set_toast(ToastKind::Error, i18n::f(Key::ErrRefreshAfterOp, &[&e]));
                    }
                    None => {
                        // 旧一代的后台解析 / 大小统计全部作废；随后触发一次渐进式刷新
                        self.snap_gen = snap_gen;
                        if let Some(c) = self.size_scan.take() {
                            c.store(true, Ordering::Relaxed);
                        }
                        self.indexing = false;
                        self.deferred_size_jobs.clear();
                        self.loading = true;
                        backend::spawn_refresh(self.tx.clone(), self.ctx.clone(), false);
                    }
                }
                self.finish_outcome(outcome);
            }
            WorkerMsg::EmptyProgress { done, total } => {
                if self.busy == Some(OpKind::Empty) {
                    self.empty_progress = Some((done, total));
                }
            }
            WorkerMsg::SizeUpdates { snap_gen, updates } => {
                if snap_gen != self.snap_gen || self.items.is_empty() {
                    return;
                }
                let mut any = false;
                for (idx, bytes, entries) in updates {
                    if let Some(it) = self.items.get_mut(idx) {
                        if it.is_dir && it.bytes.is_none() {
                            it.bytes = Some(bytes);
                            it.entries = Some(entries);
                            any = true;
                        }
                    }
                }
                if any
                    && self.sort_key == SortKey::Size
                    && self.size_resort_at.elapsed() >= Duration::from_secs(1)
                {
                    self.size_resort_at = Instant::now();
                    self.rebuild_view();
                }
            }
        }
    }

    fn index_rebuild_interval(&self) -> Duration {
        let n = self.items.len();
        if n > 200_000 {
            Duration::from_millis(4000)
        } else if n > 50_000 {
            Duration::from_millis(2000)
        } else {
            Duration::from_millis(600)
        }
    }

    fn request_repaint_if_needed(&mut self) {
        if let Some(t) = &self.toast {
            let _ = t;
            self.ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn finish_outcome(&mut self, outcome: Outcome) {
        match outcome.kind {
            OpKind::Restore => {
                if let Some(msg) = outcome.message {
                    self.selected = outcome.keep_selected.into_iter().collect();
                    let title = if outcome.success > 0 {
                        let n = outcome.success.to_string();
                        i18n::f(Key::RestoredPartialTitle, &[&n])
                    } else {
                        i18n::t(Key::RestoreFailedTitle).to_owned()
                    };
                    self.dialog = Some(Dialog::Notice { title, message: msg });
                } else {
                    let n = outcome.success.to_string();
                    self.set_toast(ToastKind::Success, i18n::f(Key::RestoredToast, &[&n]));
                }
            }
            OpKind::Purge => {
                if let Some(msg) = outcome.message {
                    self.dialog = Some(Dialog::Notice {
                        title: i18n::t(Key::PurgeFailedTitle).to_owned(),
                        message: msg,
                    });
                } else {
                    let n = outcome.success.to_string();
                    let freed = human_bytes(outcome.freed_bytes);
                    self.set_toast(
                        ToastKind::Success,
                        i18n::f(Key::PurgedToast, &[&n, &freed]),
                    );
                }
            }
            OpKind::Empty => {
                if let Some(msg) = outcome.message {
                    self.dialog = Some(Dialog::Notice {
                        title: i18n::t(Key::EmptyFailedTitle).to_owned(),
                        message: msg,
                    });
                } else if outcome.total > 0 {
                    let freed = human_bytes(outcome.freed_bytes);
                    self.set_toast(
                        ToastKind::Success,
                        i18n::f(Key::EmptiedToast, &[&freed]),
                    );
                } else {
                    self.set_toast(ToastKind::Info, i18n::t(Key::BinAlreadyEmpty).to_owned());
                }
            }
        }
    }

    // ------------------------------------------------------------ 行操作

    fn apply_row_action(&mut self, action: RowAction) {
        match action {
            RowAction::Sort(key) => {
                if self.sort_key == key {
                    self.sort_asc = !self.sort_asc;
                } else {
                    self.sort_key = key;
                    self.sort_asc = matches!(key, SortKey::Name | SortKey::Path);
                }
                self.rebuild_view();
            }
            RowAction::ToggleAll(check) => {
                if check {
                    for &vi in &self.view {
                        let id = self.items[vi].id.clone();
                        self.selected.insert(id);
                    }
                } else {
                    for &vi in &self.view {
                        let id = self.items[vi].id.clone();
                        self.selected.remove(&id);
                    }
                }
                self.anchor = None;
            }
            RowAction::Click {
                id,
                idx,
                ctrl,
                shift,
                on_checkbox,
            } => {
                if on_checkbox {
                    if !self.selected.remove(&id) {
                        self.selected.insert(id);
                    }
                    self.anchor = Some(idx);
                } else if shift {
                    if let Some(a) = self.anchor {
                        let (lo, hi) = if a <= idx { (a, idx) } else { (idx, a) };
                        if !ctrl {
                            self.selected.clear();
                        }
                        for vi in lo..=hi {
                            if let Some(&item_idx) = self.view.get(vi) {
                                let idc = self.items[item_idx].id.clone();
                                self.selected.insert(idc);
                            }
                        }
                    } else {
                        self.selected.clear();
                        self.selected.insert(id);
                        self.anchor = Some(idx);
                    }
                } else if ctrl {
                    if !self.selected.remove(&id) {
                        self.selected.insert(id);
                    }
                    self.anchor = Some(idx);
                } else {
                    self.selected.clear();
                    self.selected.insert(id);
                    self.anchor = Some(idx);
                }
            }
            RowAction::RestoreOne(id) => {
                if let Some(it) = self.items.iter().find(|i| i.id == id).cloned() {
                    self.selected.clear();
                    self.selected.insert(id);
                    self.start_restore(vec![it]);
                }
            }
            RowAction::PurgeOne(id) => {
                self.selected.clear();
                self.selected.insert(id);
                self.open_confirm_purge();
            }
            RowAction::OpenParent(parent) => {
                let _ = std::process::Command::new("explorer").arg(&parent).spawn();
            }
            RowAction::ClearSearch => {
                self.query.clear();
                self.rebuild_view();
            }
        }
    }
}

fn size_key(it: &Item) -> u64 {
    it.bytes.unwrap_or(it.entries.unwrap_or(0) as u64)
}

fn icon_color(item: &Item) -> Color32 {
    if item.is_dir {
        return Color32::from_rgb(0xF2, 0xB3, 0x3D);
    }
    let ext = item
        .name
        .rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" | "heic" | "tif" | "tiff"
        | "psd" => Color32::from_rgb(0x3B, 0x82, 0xF6),
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "ts" | "rmvb" => {
            Color32::from_rgb(0x8B, 0x5C, 0xF6)
        }
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" => Color32::from_rgb(0xEC, 0x48, 0x99),
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "iso" | "cab" => {
            Color32::from_rgb(0xD9, 0x77, 0x06)
        }
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "rtf" | "csv" => {
            Color32::from_rgb(0x16, 0xA3, 0x4A)
        }
        "pdf" => Color32::from_rgb(0xDC, 0x26, 0x26),
        "exe" | "msi" | "lnk" | "bat" | "cmd" | "com" | "scr" | "dll" | "sys" => {
            Color32::from_rgb(0x64, 0x74, 0x8B)
        }
        _ => Color32::from_rgb(0x7C, 0x8B, 0xA1),
    }
}

fn busy_text(kind: OpKind) -> &'static str {
    i18n::t(match kind {
        OpKind::Restore => Key::BusyRestore,
        OpKind::Purge => Key::BusyPurge,
        OpKind::Empty => Key::BusyEmpty,
    })
}

// ================================================================ eframe::App

static TRACE_FIRST_LOGIC: AtomicBool = AtomicBool::new(true);
static TRACE_FIRST_UI: AtomicBool = AtomicBool::new(true);
static TRACE_FIRST_LIST_UI: AtomicBool = AtomicBool::new(true);
static TRACE_FIRST_LIST_PAINT: AtomicBool = AtomicBool::new(true);

impl eframe::App for RecycleApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if TRACE_FIRST_LOGIC.swap(false, Ordering::Relaxed) {
            trace_now("first logic");
        }
        while let Ok(msg) = self.rx.try_recv() {
            self.handle_msg(msg);
        }
        if !self.indexing && !self.view.is_empty() && !self.loading {
            if TRACE_FIRST_LIST_UI.swap(false, Ordering::Relaxed) {
                trace_now("first list available");
            }
        }

        // 后台增量解析期间：按节流间隔把新条目并入排序视图
        if self.indexing
            && !self.last_index_rebuild.elapsed().is_zero()
            && self.last_index_rebuild.elapsed() >= self.index_rebuild_interval()
        {
            self.last_index_rebuild = Instant::now();
            self.rebuild_view();
            ctx.request_repaint_after(self.index_rebuild_interval());
        }

        if let Some(t) = &self.toast {
            let age = t.born.elapsed();
            if age >= t.ttl {
                self.toast = None;
            } else {
                let left = t.ttl.saturating_sub(age);
                ctx.request_repaint_after(left.min(Duration::from_millis(100)));
            }
        }

        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::F)) {
            self.focus_search_next = true;
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if TRACE_FIRST_UI.swap(false, Ordering::Relaxed) {
            trace_now("first ui enter");
        }
        let ctx = ui.ctx().clone();
        self.top_panel(ui);
        self.bottom_panel(ui);
        self.central(ui);
        self.show_dialog(&ctx);
        self.show_toast(&ctx);
        if !self.view.is_empty() && !self.loading {
            if TRACE_FIRST_LIST_PAINT.swap(false, Ordering::Relaxed) {
                trace_now("first list frame built");
            }
        }
    }
}

/// `RECYCLEBIN_TRACE=1` 时按 epoch 毫秒打印阶段时间点，便于算各阶段耗时
fn trace_now(tag: &str) {
    if std::env::var_os("RECYCLEBIN_TRACE").is_some() {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        eprintln!("[trace] {tag} t={ms}");
    }
}

impl RecycleApp {
    // ------------------------------------------------------------ 顶栏

    fn top_panel(&mut self, root: &mut Ui) {
        egui::Panel::top("top")
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::NONE
                    .fill(SURFACE)
                    .inner_margin(Margin {
                        left: PAGE_PAD as i8,
                        right: PAGE_PAD as i8,
                        top: 14,
                        bottom: 13,
                    }),
            )
            .show(root, |ui| {
                self.header_row(ui);
                ui.add_space(10.0);
                self.toolbar_row(ui);
            });
        egui::Panel::top("top_line")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(1.0)
            .frame(Frame::NONE.fill(BORDER))
            .show(root, |_| {});
    }

    fn header_row(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            widgets::logo(ui, 44.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new(i18n::t(Key::AppTitle)).font(bold(23.0)).color(TEXT));
                ui.label(
                    RichText::new(i18n::t(Key::Subtitle))
                        .font(regular(12.0))
                        .color(TEXT_3),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                stat_pill(ui, i18n::t(Key::StatUsed), &human_bytes(self.total_bytes()));
                stat_pill(ui, i18n::t(Key::StatItems), &fmt_count(self.items.len()));
                // 语言切换：放在统计胶囊左侧；切换后立即刷新标题与全部文案
                if let Some(lang) = lang_selector(ui) {
                    i18n::set(lang);
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Title(
                        i18n::t(Key::AppTitle).to_owned(),
                    ));
                    ui.ctx().request_repaint();
                }
            });
        });
    }

    fn toolbar_row(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;

            let (changed, search_resp) = search_box(ui, &mut self.query, 292.0);
            if self.focus_search_next {
                search_resp.request_focus();
                self.focus_search_next = false;
            }
            if changed {
                self.rebuild_view();
            }
            if !self.query.is_empty() {
                let mut clear = false;
                ui.scope(|ui| {
                    let w = &mut ui.visuals_mut().widgets;
                    for s in [
                        &mut w.inactive,
                        &mut w.hovered,
                        &mut w.active,
                        &mut w.noninteractive,
                    ] {
                        s.weak_bg_fill = Color32::TRANSPARENT;
                        s.bg_fill = Color32::TRANSPARENT;
                        s.bg_stroke = Stroke::NONE;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(i18n::t(Key::ClearSearch))
                                    .font(regular(12.5))
                                    .color(ACCENT),
                            )
                            .frame(false),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .clicked()
                    {
                        clear = true;
                    }
                });
                if clear {
                    self.query.clear();
                    self.rebuild_view();
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let idle = self.busy.is_none() && !self.loading;
                let sel_count = self.selected.len();
                let has_sel = sel_count > 0;

                let can_empty = idle && !self.items.is_empty();
                if widgets::action_button(ui, i18n::t(Key::BtnEmpty), BtnPalette::solid_danger(), can_empty, 98.0)
                    .clicked()
                {
                    let known = self.items.iter().any(|i| i.bytes.is_some());
                    self.dialog = Some(Dialog::ConfirmEmpty {
                        count: if self.indexing {
                            None
                        } else {
                            Some(self.items.len())
                        },
                        size_text: if !self.indexing && known {
                            Some(human_bytes(self.total_bytes()))
                        } else {
                            None
                        },
                    });
                }

                let del_label = if has_sel {
                    i18n::f(Key::BtnPurgeN, &[&sel_count.to_string()])
                } else {
                    i18n::t(Key::BtnPurge).to_owned()
                };
                if widgets::action_button(ui, &del_label, BtnPalette::soft_danger(), idle && has_sel, 96.0)
                    .clicked()
                {
                    self.open_confirm_purge();
                }

                let res_label = if has_sel {
                    i18n::f(Key::BtnRestoreN, &[&sel_count.to_string()])
                } else {
                    i18n::t(Key::BtnRestore).to_owned()
                };
                if widgets::action_button(ui, &res_label, BtnPalette::soft_accent(), idle && has_sel, 84.0)
                    .clicked()
                {
                    self.start_restore(self.selected_items());
                }

                let refresh_label = if self.loading { i18n::t(Key::BtnRefreshing) } else { i18n::t(Key::BtnRefresh) };
                if widgets::action_button(ui, refresh_label, BtnPalette::secondary(), idle, 72.0)
                    .clicked()
                {
                    self.start_refresh();
                }
            });
        });
    }

    // ------------------------------------------------------------ 底部状态栏

    fn bottom_panel(&mut self, root: &mut Ui) {
        egui::Panel::bottom("status")
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::NONE
                    .fill(SURFACE)
                    .inner_margin(Margin {
                        left: PAGE_PAD as i8,
                        right: PAGE_PAD as i8,
                        top: 8,
                        bottom: 8,
                    }),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    if let Some(kind) = self.busy {
                        ui.add(egui::Spinner::new().size(12.0).color(ACCENT));
                        let label = match (kind, self.empty_progress) {
                            (OpKind::Empty, Some((done, total))) => {
                                let a = fmt_count(done);
                                let b = fmt_count(total);
                                i18n::f(Key::BusyEmptyProgress, &[&a, &b])
                            }
                            _ => busy_text(kind).to_owned(),
                        };
                        ui.label(
                            RichText::new(label)
                                .font(regular(12.5))
                                .color(TEXT_2),
                        );
                    } else if self.loading {
                        ui.add(egui::Spinner::new().size(12.0).color(ACCENT));
                        ui.label(
                            RichText::new(i18n::t(Key::LoadingBin))
                                .font(regular(12.5))
                                .color(TEXT_2),
                        );
                    } else if self.indexing {
                        ui.add(egui::Spinner::new().size(12.0).color(ACCENT));
                        let args = [fmt_count(self.index_done), fmt_count(self.index_total)];
                        ui.label(
                            RichText::new(i18n::f(Key::IndexingStatus, &[&args[0], &args[1]]))
                                .font(regular(12.5))
                                .color(TEXT_2),
                        );
                    } else if let Some(at) = self.refreshed_at {
                        let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 3.5, SUCCESS);
                        let hm = at.format("%H:%M:%S").to_string();
                        ui.label(
                            RichText::new(i18n::f(Key::ListUpdatedAt, &[&hm]))
                                .font(regular(12.5))
                                .color(TEXT_2),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(i18n::t(Key::Footer))
                                .font(regular(12.0))
                                .color(TEXT_3),
                        );
                    });
                });
            });
        egui::Panel::bottom("status_line")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(1.0)
            .frame(Frame::NONE.fill(BORDER))
            .show(root, |_| {});
    }

    // ------------------------------------------------------------ 中央列表

    fn central(&mut self, root: &mut Ui) {
        egui::CentralPanel::no_frame()
            .frame(Frame::NONE.fill(BG).inner_margin(Margin {
                left: PAGE_PAD as i8,
                right: PAGE_PAD as i8,
                top: 14,
                bottom: 12,
            }))
            .show(root, |ui| {
                let full = ui.available_size();
                Frame::NONE
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::ZERO)
                    .show(ui, |ui| {
                        ui.set_min_size(full);
                        ui.set_max_size(full);
                        self.card_contents(ui, full);
                    });
            });
    }

    fn card_contents(&mut self, ui: &mut Ui, full: egui::Vec2) {
        if self.items.is_empty() {
            if self.loading || self.indexing {
                let text = if self.indexing && self.index_total > 0 {
                    i18n::f(
                        Key::LoadingProgress,
                        &[&fmt_count(self.index_done), &fmt_count(self.index_total)],
                    )
                } else {
                    i18n::t(Key::LoadingBin).to_owned()
                };
                ui.allocate_ui_with_layout(full, Layout::top_down(Align::Center), |ui| {
                    ui.add_space(full.y * 0.38);
                    ui.add(egui::Spinner::new().size(28.0).color(ACCENT));
                    ui.add_space(8.0);
                    ui.label(RichText::new(text).font(regular(13.5)).color(TEXT_2));
                });
            } else {
                self.empty_state(ui, full);
            }
            return;
        }

        let mut actions: Vec<RowAction> = Vec::new();
        self.table_header(ui, &mut actions);

        // 表头下方分隔线
        let (sep_rect, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(sep_rect, 0.0, BORDER);

        if self.view.is_empty() {
            self.no_results(ui, &mut actions);
        } else {
            self.table_body(ui, &mut actions);
        }

        for a in actions {
            self.apply_row_action(a);
        }
    }

    fn table_header(&mut self, ui: &mut Ui, actions: &mut Vec<RowAction>) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(width, HEADER_H), Sense::hover());
        let p = ui.painter().clone();
        p.rect_filled(
            rect,
            CornerRadius {
                nw: 13,
                ne: 13,
                sw: 0,
                se: 0,
            },
            SURFACE_SOFT,
        );

        let cols = Columns::new(rect.left(), rect.right() - SCROLL_GUTTER);

        // 全选复选框（三态）
        let n_view = self.view.len();
        let sel_in_view = if self.selected.is_empty() {
            0
        } else {
            self.view
                .iter()
                .filter(|&&i| self.selected.contains(&self.items[i].id))
                .count()
        };
        let all = n_view > 0 && sel_in_view == n_view;
        let some = sel_in_view > 0 && sel_in_view < n_view;
        let idle = self.busy.is_none() && !self.loading;

        let cb_rect =
            Rect::from_center_size(pos2(cols.check_cx, rect.center().y), egui::Vec2::splat(18.0));
        let cb_hit = ui.interact(cb_rect.expand(6.0), ui.scope_id().with("hdr_cb"), Sense::click());
        widgets::paint_checkbox(&p, cb_rect, all, some, idle, idle && cb_hit.hovered());
        if idle && cb_hit.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if idle && cb_hit.clicked() {
            actions.push(RowAction::ToggleAll(!all));
        }

        // 可排序表头
        let sort_key = self.sort_key;
        let sort_asc = self.sort_asc;
        let cells: [(SortKey, &str, f32, f32, bool); 4] = [
            (SortKey::Name, i18n::t(Key::ColName), cols.name_x0, cols.name_x1, false),
            (SortKey::Path, i18n::t(Key::ColPath), cols.path_x0, cols.path_x1, false),
            (SortKey::Deleted, i18n::t(Key::ColDeleted), cols.time_x0, cols.time_x1, false),
            (SortKey::Size, i18n::t(Key::ColSize), cols.size_x0, cols.size_x1, true),
        ];
        for (key, label, x0, x1, right) in cells {
            let crect = Rect::from_min_max(pos2(x0, rect.top()), pos2(x1, rect.bottom()));
            let hit = ui.interact(crect, ui.scope_id().with(("hdr", key as u8)), Sense::click());
            let active = sort_key == key;
            let hovered = hit.hovered();
            let color = if active { TEXT } else { TEXT_2 };
            let font = if active { bold(12.5) } else { regular(12.5) };
            let galley = p.layout_no_wrap(label.to_owned(), font, color);
            let (tx, ty) = if right {
                (
                    x1 - galley.size().x,
                    rect.center().y - galley.size().y / 2.0,
                )
            } else {
                (x0, rect.center().y - galley.size().y / 2.0)
            };
            p.galley(pos2(tx, ty), galley.clone(), color);
            if active {
                let ax = if right {
                    tx - 10.0
                } else {
                    tx + galley.size().x + 9.0
                };
                widgets::sort_arrow(&p, pos2(ax, rect.center().y), sort_asc, ACCENT);
            }
            if hovered {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if hit.clicked() {
                actions.push(RowAction::Sort(key));
            }
        }
    }

    fn table_body(&mut self, ui: &mut Ui, actions: &mut Vec<RowAction>) {
        let avail = ui.available_rect_before_wrap();
        let width = avail.width();
        let height = avail.height();
        let row_w = (width - SCROLL_GUTTER).max(200.0);

        let view = std::mem::take(&mut self.view);
        let items = &self.items;
        let selected = &self.selected;
        let idle = self.busy.is_none() && !self.loading;

        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let mut body_ui =
            ui.new_child(UiBuilder::new().max_rect(avail).layout(Layout::top_down(Align::Min)));
        ScrollArea::vertical()
            .id_salt("bin_scroll")
            .auto_shrink([false, false])
            .max_height(height)
            .show_rows(&mut body_ui, ROW_H, view.len(), |ui, range| {
                let p = ui.painter().clone();
                for row_i in range {
                    let item = &items[view[row_i]];
                    let is_sel = selected.contains(&item.id);
                    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, ROW_H), Sense::click());
                    // 以行矩形自身的左右边界排布各列，保证与表头列位置一致
                    let cols = Columns::new(rect.left(), rect.right());
                    let hovered = resp.hovered();

                    // 行背景
                    if is_sel {
                        p.rect_filled(rect, 0.0, if hovered { ACCENT_SOFT_HOVER } else { ACCENT_SOFT });
                    } else if hovered {
                        p.rect_filled(rect, 0.0, ROW_HOVER);
                    }

                    // 勾选框
                    let cb_rect = Rect::from_center_size(
                        pos2(cols.check_cx, rect.center().y),
                        egui::Vec2::splat(18.0),
                    );
                    let over_cb = hovered
                        && ui
                            .input(|i| i.pointer.hover_pos())
                            .is_some_and(|pos| pos.x < cols.left + CHECK_W);
                    widgets::paint_checkbox(&p, cb_rect, is_sel, false, idle, idle && over_cb);

                    // 图标
                    widgets::paint_item_icon(
                        &p,
                        pos2(cols.name_x0 + 12.0, rect.center().y),
                        item.is_dir,
                        icon_color(item),
                    );

                    // 名称
                    let name_w = (cols.name_x1 - (cols.name_x0 + 26.0)).max(40.0);
                    let name_color = if idle { TEXT } else { TEXT_2 };
                    let g = WidgetText::from(
                        RichText::new(&item.name).font(regular(13.5)).color(name_color),
                    )
                    .into_galley(ui, Some(TextWrapMode::Truncate), name_w, TextStyle::Body);
                    p.galley(
                        pos2(cols.name_x0 + 26.0, rect.center().y - g.size().y / 2.0),
                        g,
                        name_color,
                    );

                    // 原位置
                    let path_w = (cols.path_x1 - cols.path_x0).max(40.0);
                    let g = WidgetText::from(
                        RichText::new(&*item.parent).font(regular(12.5)).color(TEXT_2),
                    )
                    .into_galley(ui, Some(TextWrapMode::Truncate), path_w, TextStyle::Body);
                    p.galley(
                        pos2(cols.path_x0, rect.center().y - g.size().y / 2.0),
                        g,
                        TEXT_2,
                    );

                    // 删除时间
                    let time_text = item
                        .deleted
                        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| i18n::t(Key::TimeUnknown).to_owned());
                    let g = p.layout_no_wrap(time_text, regular(12.5), TEXT_2);
                    p.galley(
                        pos2(cols.time_x0, rect.center().y - g.size().y / 2.0),
                        g,
                        TEXT_2,
                    );

                    // 大小（右对齐）
                    let g = p.layout_no_wrap(item.size_text(), regular(12.5), TEXT_2);
                    p.galley(
                        pos2(cols.size_x1 - g.size().x, rect.center().y - g.size().y / 2.0),
                        g,
                        TEXT_2,
                    );

                    // 交互
                    if idle {
                        if hovered && over_cb {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        }
                        if resp.double_clicked() {
                            if let Some(pos) = resp.interact_pointer_pos() {
                                if pos.x >= cols.left + CHECK_W {
                                    actions.push(RowAction::RestoreOne(item.id.clone()));
                                }
                            }
                        } else if resp.clicked() {
                            if let Some(pos) = resp.interact_pointer_pos() {
                                let (ctrl, shift) = ui.input(|i| {
                                    (
                                        i.modifiers.ctrl || i.modifiers.command,
                                        i.modifiers.shift,
                                    )
                                });
                                actions.push(RowAction::Click {
                                    id: item.id.clone(),
                                    idx: row_i,
                                    ctrl,
                                    shift,
                                    on_checkbox: pos.x < cols.left + CHECK_W,
                                });
                            }
                        }

                        let id_for_menu = item.id.clone();
                        let parent = item.parent.clone();
                        let parent_exists = std::path::Path::new(&*parent).is_dir();
                        resp.context_menu(|ui| {
                            ui.set_min_width(160.0);
                            if ui.button(i18n::t(Key::BtnRestore)).clicked() {
                                actions.push(RowAction::RestoreOne(id_for_menu.clone()));
                                ui.close();
                            }
                            if ui.button(i18n::t(Key::MenuPurge)).clicked() {
                                actions.push(RowAction::PurgeOne(id_for_menu.clone()));
                                ui.close();
                            }
                            ui.separator();
                            ui.add_enabled_ui(parent_exists, |ui| {
                                if ui.button(i18n::t(Key::MenuOpenParent)).clicked() {
                                    actions.push(RowAction::OpenParent(parent.to_string()));
                                    ui.close();
                                }
                            });
                        });
                    }
                }
            });
        self.view = view;
    }

    fn empty_state(&mut self, ui: &mut Ui, full: egui::Vec2) {
        ui.allocate_ui_with_layout(full, Layout::top_down(Align::Center), |ui| {
            ui.add_space((full.y * 0.5 - 150.0).max(24.0));
            widgets::empty_art(ui);
            ui.add_space(10.0);
            ui.label(RichText::new(i18n::t(Key::EmptyTitle)).font(bold(18.0)).color(TEXT));
            ui.add_space(4.0);
            ui.label(
                RichText::new(i18n::t(Key::EmptyDesc))
                    .font(regular(13.5))
                    .color(TEXT_2),
            );
            ui.add_space(14.0);
            let hint_rect = ui.allocate_exact_size(vec2(260.0, 30.0), Sense::hover()).0;
            let _ = hint_rect;
            ui.label(
                RichText::new(i18n::t(Key::EmptyHint))
                    .font(regular(12.0))
                    .color(TEXT_3),
            );
        });
    }

    fn no_results(&mut self, ui: &mut Ui, actions: &mut Vec<RowAction>) {
        let h = ui.available_height();
        let mut cleared = false;
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), h),
            Layout::top_down(Align::Center),
            |ui| {
                ui.add_space((h * 0.5 - 96.0).max(16.0));
                let (r, _) = ui.allocate_exact_size(vec2(56.0, 56.0), Sense::hover());
                let c = r.center();
                ui.painter().circle_filled(c, 28.0, SURFACE_SOFT);
                ui.painter().circle_stroke(c - vec2(2.0, 2.0), 9.0, Stroke::new(2.2, TEXT_3));
                ui.painter().line_segment(
                    [c + vec2(5.0, 5.0), c + vec2(14.0, 14.0)],
                    Stroke::new(2.2, TEXT_3),
                );
                ui.add_space(8.0);
                ui.label(RichText::new(i18n::t(Key::NoResTitle)).font(bold(16.0)).color(TEXT));
                ui.add_space(2.0);
                ui.label(
                    RichText::new(i18n::t(Key::NoResDesc))
                        .font(regular(13.0))
                        .color(TEXT_2),
                );
                ui.add_space(10.0);
                if widgets::action_button(ui, i18n::t(Key::ClearSearch), BtnPalette::soft_accent(), true, 88.0)
                    .clicked()
                {
                    cleared = true;
                }
            },
        );
        if cleared {
            actions.push(RowAction::ClearSearch);
        }
    }

    // ------------------------------------------------------------ 对话框

    fn show_dialog(&mut self, ctx: &egui::Context) {
        enum Act {
            None,
            Close,
            Purge(HashSet<String>),
            Empty,
        }

        let Some(dialog) = self.dialog.take() else {
            return;
        };
        let mut act = Act::None;

        let frame = Frame::NONE
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::same(24));
        let mr = Modal::new(Id::unique("app_dialog"))
            .frame(frame)
            .backdrop_color(Color32::from_black_alpha(90))
            .show(ctx, |ui| match &dialog {
                Dialog::ConfirmPurge {
                    ids,
                    count,
                    size_text,
                } => {
                    ui.set_width(430.0);
                    ui.horizontal(|ui| {
                        widgets::round_glyph(ui, "!", DANGER_SOFT, DANGER, 40.0);
                        ui.add_space(2.0);
                        ui.label(RichText::new(i18n::t(Key::PurgeDialogTitle)).font(bold(18.0)).color(TEXT));
                    });
                    ui.add_space(14.0);
                    let size_part = size_text
                        .as_ref()
                        .map(|s| i18n::f(Key::SizePart, &[s]))
                        .unwrap_or_default();
                    let count_s = count.to_string();
                    ui.label(
                        RichText::new(i18n::f(Key::PurgeDialogBody, &[&count_s, &size_part]))
                        .font(regular(13.5))
                        .color(TEXT_2),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(i18n::t(Key::PurgeDialogNote))
                            .font(regular(12.5))
                            .color(TEXT_3),
                    );
                    ui.add_space(20.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if widgets::action_button(
                            ui,
                            i18n::t(Key::BtnPurge),
                            BtnPalette::solid_danger(),
                            true,
                            92.0,
                        )
                        .clicked()
                        {
                            act = Act::Purge(ids.clone());
                        }
                        if widgets::action_button(ui, i18n::t(Key::BtnCancel), BtnPalette::secondary(), true, 76.0)
                            .clicked()
                        {
                            act = Act::Close;
                        }
                    });
                }
                Dialog::ConfirmEmpty { count, size_text } => {
                    ui.set_width(430.0);
                    ui.horizontal(|ui| {
                        widgets::round_glyph(ui, "!", DANGER_SOFT, DANGER, 40.0);
                        ui.add_space(2.0);
                        ui.label(RichText::new(i18n::t(Key::EmptyDialogTitle)).font(bold(18.0)).color(TEXT));
                    });
                    ui.add_space(14.0);
                    let size_part = size_text
                        .as_ref()
                        .map(|s| i18n::f(Key::SizePart, &[s]))
                        .unwrap_or_default();
                    let what = match count {
                        Some(c) => i18n::f(Key::EmptyDialogAllN, &[&c.to_string()]),
                        None => i18n::t(Key::EmptyDialogAll).to_owned(),
                    };
                    ui.label(
                        RichText::new(i18n::f(Key::EmptyDialogBody, &[&what, &size_part]))
                        .font(regular(13.5))
                        .color(TEXT_2),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(i18n::t(Key::EmptyDialogNote))
                            .font(regular(12.5))
                            .color(TEXT_3),
                    );
                    ui.add_space(20.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if widgets::action_button(
                            ui,
                            i18n::t(Key::BtnEmpty),
                            BtnPalette::solid_danger(),
                            true,
                            98.0,
                        )
                        .clicked()
                        {
                            act = Act::Empty;
                        }
                        if widgets::action_button(ui, i18n::t(Key::BtnCancel), BtnPalette::secondary(), true, 76.0)
                            .clicked()
                        {
                            act = Act::Close;
                        }
                    });
                }
                Dialog::Notice { title, message } => {
                    ui.set_width(470.0);
                    ui.horizontal(|ui| {
                        widgets::round_glyph(
                            ui,
                            "!",
                            Color32::from_rgb(0xFD, 0xF3, 0xE1),
                            WARNING,
                            40.0,
                        );
                        ui.add_space(2.0);
                        ui.label(RichText::new(title).font(bold(17.0)).color(TEXT));
                    });
                    ui.add_space(14.0);
                    ui.label(RichText::new(message).font(regular(13.0)).color(TEXT_2));
                    ui.add_space(20.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::action_button(
                            ui,
                            i18n::t(Key::BtnOk),
                            BtnPalette::solid_accent(),
                            true,
                            84.0,
                        )
                        .clicked()
                        {
                            act = Act::Close;
                        }
                    });
                }
            });

        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let dismissed = mr.should_close() || esc;
        let keep_open = matches!(act, Act::None) && !dismissed;

        match act {
            Act::Purge(ids) => self.start_purge(&ids),
            Act::Empty => self.start_empty(),
            Act::None | Act::Close => {}
        }
        if keep_open {
            self.dialog = Some(dialog);
        }
    }

    // ------------------------------------------------------------ Toast

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(t) = &self.toast else { return };
        let age = t.born.elapsed().as_secs_f32();
        let ttl = t.ttl.as_secs_f32();
        let fade_in = (age / 0.14).clamp(0.0, 1.0);
        let fade_out = ((ttl - age) / 0.35).clamp(0.0, 1.0);
        let alpha = fade_in.min(fade_out).clamp(0.0, 1.0);
        if alpha <= 0.01 {
            return;
        }
        let dot = match t.kind {
            ToastKind::Success => Color32::from_rgb(0x4A, 0xDE, 0x80),
            ToastKind::Info => Color32::from_rgb(0x7F, 0xB0, 0xFF),
            ToastKind::Warning => Color32::from_rgb(0xF5, 0xB4, 0x4C),
            ToastKind::Error => Color32::from_rgb(0xFF, 0x6B, 0x6B),
        };
        let bg = Color32::from_rgb(0x22, 0x2A, 0x38).gamma_multiply(0.97 * alpha);
        egui::Area::new(Id::unique("toast"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, [0.0, -48.0])
            .interactable(false)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(bg)
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let (r, _) =
                                ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
                            ui.painter().circle_filled(r.center(), 4.2, dot.gamma_multiply(alpha));
                            ui.label(
                                RichText::new(&t.text)
                                    .font(regular(13.0))
                                    .color(Color32::WHITE.gamma_multiply(alpha)),
                            );
                        });
                    });
            });
    }
}

// ================================================================ 小组件

fn stat_pill(ui: &mut Ui, label: &str, value: &str) {
    Frame::NONE
        .fill(SURFACE_SOFT)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(18))
        .inner_margin(Margin::symmetric(14, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new(label).font(regular(12.5)).color(TEXT_3));
                ui.label(RichText::new(value).font(bold(13.5)).color(TEXT));
            });
        });
}

/// 语言下拉：胶囊按钮（地球图标 + 当前语言原生名 + 下拉箭头），点击弹出语言菜单。
/// 返回 `Some(lang)` 表示用户选了新语言。
fn lang_selector(ui: &mut Ui) -> Option<i18n::Lang> {
    let cur = i18n::current();
    let galley = ui
        .painter()
        .layout_no_wrap(cur.native().to_owned(), regular(12.5), TEXT);
    let pad_x = 12.0;
    let icon_w = 15.0;
    let arrow_w = 9.0;
    let gap = 6.0;
    let w = pad_x * 2.0 + icon_w + gap + galley.size().x + gap + arrow_w;
    let h = 34.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let (bg, stroke) = if resp.hovered() {
        (ACCENT_SOFT, Stroke::new(1.0, ACCENT))
    } else {
        (SURFACE_SOFT, Stroke::new(1.0, BORDER))
    };
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(17), bg, stroke, StrokeKind::Inside);
    // 地球图标
    let c = pos2(rect.left() + pad_x + icon_w / 2.0, rect.center().y);
    let ic = TEXT_2;
    let s = Stroke::new(1.3, ic);
    p.circle_stroke(c, 6.2, s);
    p.line_segment([pos2(c.x - 6.2, c.y), pos2(c.x + 6.2, c.y)], s);
    let mut meridian = Vec::with_capacity(17);
    for i in 0..=16 {
        let t = i as f32 / 16.0 * std::f32::consts::TAU;
        meridian.push(pos2(c.x + 2.8 * t.cos(), c.y + 6.2 * t.sin()));
    }
    p.add(egui::Shape::line(meridian, s));
    // 当前语言名
    let tx = rect.left() + pad_x + icon_w + gap;
    p.galley(
        pos2(tx, rect.center().y - galley.size().y / 2.0),
        galley,
        TEXT,
    );
    // 下拉箭头
    let ax = rect.right() - pad_x - arrow_w / 2.0;
    let ay = rect.center().y;
    let as_ = Stroke::new(1.5, TEXT_2);
    p.line_segment([pos2(ax - 3.6, ay - 1.8), pos2(ax, ay + 1.8)], as_);
    p.line_segment([pos2(ax, ay + 1.8), pos2(ax + 3.6, ay - 1.8)], as_);

    let mut chosen = None;
    egui::Popup::menu(&resp).gap(6.0).show(|ui| {
        ui.set_min_width(150.0);
        for &l in &i18n::Lang::ALL {
            let selected = l == cur;
            let label = if selected {
                format!("✓  {}", l.native())
            } else {
                format!("    {}", l.native())
            };
            let btn = egui::Button::new(RichText::new(label).font(regular(13.0)))
                .selected(selected)
                .frame(false);
            if ui.add_sized([ui.available_width(), 28.0], btn).clicked() {
                chosen = Some(l);
                ui.close();
            }
        }
    });
    chosen
}

fn search_box(ui: &mut Ui, query: &mut String, width: f32) -> (bool, egui::Response) {
    let resp = Frame::NONE
        .fill(SURFACE_SOFT)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (icon_rect, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                let p = ui.painter();
                let c = icon_rect.center() - vec2(1.4, 1.4);
                p.circle_stroke(c, 4.3, Stroke::new(1.6, TEXT_3));
                p.line_segment(
                    [c + vec2(3.2, 3.2), c + vec2(6.4, 6.4)],
                    Stroke::new(1.6, TEXT_3),
                );
                ui.add(
                    TextEdit::singleline(query)
                        .frame(Frame::NONE)
                        .hint_text(
                            RichText::new(i18n::t(Key::SearchHint))
                                .font(regular(13.0))
                                .color(TEXT_3),
                        )
                        .font(regular(13.5))
                        .text_color(TEXT)
                        .desired_width(width - 56.0)
                        .margin(Margin::symmetric(0, 2)),
                )
            })
            .inner
        });
    (resp.inner.changed(), resp.inner)
}

#[allow(dead_code)]
fn unused_stroke_kind() -> StrokeKind {
    StrokeKind::Inside
}

/// 数字千分位：1234567 → 1,234,567
fn fmt_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 不区分大小写的包含判断（`needle_lower` 为小写；纯 ASCII 时零分配比较）
fn contains_ci(hay: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() {
        let hb = hay.as_bytes();
        let nb = needle_lower.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
    } else {
        hay.to_lowercase().contains(needle_lower)
    }
}

/// 不区分大小写的字符串比较（ASCII 大小写折叠）
fn cmp_ci(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.bytes().map(|c| c.to_ascii_lowercase());
    let mut bi = b.bytes().map(|c| c.to_ascii_lowercase());
    loop {
        match (ai.next(), bi.next()) {
            (Some(x), Some(y)) => {
                let o = x.cmp(&y);
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
            }
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
        }
    }
}
use crate::decoder::{decode_full, decode_thumbnail, make_thumb_from_decoded, DecodedImage};
use crossbeam_channel::{unbounded, Receiver, Sender};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// 全尺寸解码 LRU 缓存上限（384 MB 或最多 14 张图，零内存暴涨风险）
const MAX_CACHE_BYTES: usize = 384 * 1024 * 1024;
const MAX_CACHE_ITEMS: usize = 14;
/// 缩略图缓存上限
const MAX_THUMB_ITEMS: usize = 256;

#[derive(Clone)]
pub enum CacheEntry {
    Ready(Arc<DecodedImage>),
    Error(String),
}

struct DecodeJob {
    path: PathBuf,
    generation: u64,
    high_priority: bool,
}

struct DecodeResult {
    path: PathBuf,
    entry: CacheEntry,
}

struct ThumbResult {
    path: PathBuf,
    rgba: Option<(u32, u32, Vec<u8>)>,
}

pub struct ImageCache {
    entries: HashMap<PathBuf, CacheEntry>,
    lru: VecDeque<PathBuf>,
    total_bytes: usize,
    in_flight: HashSet<PathBuf>,

    // 缩略图缓存
    thumbs: HashMap<PathBuf, Option<(u32, u32, Vec<u8>)>>,
    thumb_lru: VecDeque<PathBuf>,
    thumb_in_flight: HashSet<PathBuf>,

    // 异步调度通道
    high_tx: Sender<DecodeJob>,
    low_tx: Sender<DecodeJob>,
    res_rx: Receiver<DecodeResult>,

    thumb_tx: Sender<PathBuf>,
    thumb_rx: Receiver<ThumbResult>,

    generation: Arc<AtomicU64>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl ImageCache {
    pub fn new() -> Self {
        let (high_tx, high_rx) = unbounded::<DecodeJob>();
        let (low_tx, low_rx) = unbounded::<DecodeJob>();
        let (res_tx, res_rx) = unbounded::<DecodeResult>();
        let (thumb_tx, thumb_rx_in) = unbounded::<PathBuf>();
        let (thumb_res_tx, thumb_rx) = unbounded::<ThumbResult>();

        let generation = Arc::new(AtomicU64::new(1));
        let repaint_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));

        // 启动 4 个全尺寸并发解码工作线程（优先抢占处理当前正在看的图片）
        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(4);

        for idx in 0..worker_count {
            let h_rx = high_rx.clone();
            let l_rx = low_rx.clone();
            let r_tx = res_tx.clone();
            let gen = generation.clone();
            let ctx_holder = repaint_ctx.clone();
            thread::Builder::new()
                .name(format!("fv-decode-{}", idx))
                .spawn(move || loop {
                    // 优先消费高优队列（当前主图）
                    let job = if let Ok(j) = h_rx.try_recv() {
                        j
                    } else {
                        crossbeam_channel::select! {
                            recv(h_rx) -> msg => match msg { Ok(j) => j, Err(_) => break },
                            recv(l_rx) -> msg => match msg { Ok(j) => j, Err(_) => break },
                        }
                    };

                    // 如果快速翻页导致旧预加载任务过期，直接丢弃，绝不积压卡顿！
                    let cur_gen = gen.load(Ordering::Relaxed);
                    if !job.high_priority && job.generation + 1 < cur_gen {
                        continue;
                    }
                    if job.high_priority && job.generation < cur_gen {
                        continue;
                    }

                    let entry = match decode_full(&job.path) {
                        Ok(img) => CacheEntry::Ready(Arc::new(img)),
                        Err(err) => CacheEntry::Error(err),
                    };

                    let _ = r_tx.send(DecodeResult {
                        path: job.path,
                        entry,
                    });
                    if let Ok(guard) = ctx_holder.lock() {
                        if let Some(ctx) = guard.as_ref() {
                            ctx.request_repaint();
                        }
                    }
                })
                .ok();
        }

        // 启动多核并发缩略图后台线程（3–6 线程并行解码，大幅提速数百张 HEIC/JPG 目录缩略图栏）
        let thumb_workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(3, 6))
            .unwrap_or(4);
        for idx in 0..thumb_workers {
            let t_rx = thumb_rx_in.clone();
            let tr_tx = thumb_res_tx.clone();
            let ctx_holder = repaint_ctx.clone();
            thread::Builder::new()
                .name(format!("fv-thumb-{}", idx))
                .spawn(move || {
                    while let Ok(path) = t_rx.recv() {
                        let rgba = decode_thumbnail(&path).ok();
                        let _ = tr_tx.send(ThumbResult { path, rgba });
                        if let Ok(guard) = ctx_holder.lock() {
                            if let Some(ctx) = guard.as_ref() {
                                ctx.request_repaint();
                            }
                        }
                    }
                })
                .ok();
        }

        Self {
            entries: HashMap::new(),
            lru: VecDeque::new(),
            total_bytes: 0,
            in_flight: HashSet::new(),
            thumbs: HashMap::new(),
            thumb_lru: VecDeque::new(),
            thumb_in_flight: HashSet::new(),
            high_tx,
            low_tx,
            res_rx,
            thumb_tx,
            thumb_rx,
            generation,
            repaint_ctx,
        }
    }

    pub fn bind_context(&self, ctx: &egui::Context) {
        if let Ok(mut guard) = self.repaint_ctx.lock() {
            if guard.is_none() {
                *guard = Some(ctx.clone());
            }
        }
    }

    /// 每次切图递增代数，自动作废过时的排队解码任务
    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 轮询拉取所有后台刚解码完的结果（非阻塞）
    pub fn poll(&mut self) -> Vec<PathBuf> {
        let mut completed = Vec::new();
        while let Ok(res) = self.res_rx.try_recv() {
            self.in_flight.remove(&res.path);
            let added_bytes = match &res.entry {
                CacheEntry::Ready(img) => img.byte_size,
                CacheEntry::Error(_) => 0,
            };
            if let Some(CacheEntry::Ready(old)) = self.entries.insert(res.path.clone(), res.entry) {
                self.total_bytes = self.total_bytes.saturating_sub(old.byte_size);
            }
            self.total_bytes += added_bytes;
            self.touch_lru(&res.path);
            completed.push(res.path);
        }
        self.evict_if_needed();

        while let Ok(tr) = self.thumb_rx.try_recv() {
            self.thumb_in_flight.remove(&tr.path);
            self.thumbs.insert(tr.path.clone(), tr.rgba);
            self.thumb_lru.retain(|p| p != &tr.path);
            self.thumb_lru.push_back(tr.path);
            while self.thumb_lru.len() > MAX_THUMB_ITEMS {
                if let Some(old) = self.thumb_lru.pop_front() {
                    self.thumbs.remove(&old);
                }
            }
        }

        completed
    }

    pub fn get(&mut self, path: &Path) -> Option<CacheEntry> {
        let key = path.to_path_buf();
        if let Some(entry) = self.entries.get(&key).cloned() {
            self.touch_lru(&key);
            return Some(entry);
        }
        None
    }

    pub fn request_current(&mut self, path: &Path, gen: u64) {
        let key = path.to_path_buf();
        if self.entries.contains_key(&key) || self.in_flight.contains(&key) {
            return;
        }
        self.in_flight.insert(key.clone());
        let _ = self.high_tx.send(DecodeJob {
            path: key,
            generation: gen,
            high_priority: true,
        });
    }

    pub fn request_preload(&mut self, paths: &[PathBuf], gen: u64) {
        for p in paths {
            if self.entries.contains_key(p) || self.in_flight.contains(p) {
                continue;
            }
            self.in_flight.insert(p.clone());
            let _ = self.low_tx.send(DecodeJob {
                path: p.clone(),
                generation: gen,
                high_priority: false,
            });
        }
    }

    pub fn get_or_request_thumb(&mut self, path: &Path) -> Option<&(u32, u32, Vec<u8>)> {
        let key = path.to_path_buf();
        if !self.thumbs.contains_key(&key) {
            // 若内存已有全尺寸缓存，直接 <1ms 内存降采样生成缩略图，避免重复读盘解码
            if let Some(CacheEntry::Ready(img)) = self.entries.get(&key) {
                if let Some(thumb) = make_thumb_from_decoded(img) {
                    self.thumbs.insert(key.clone(), Some(thumb));
                    self.thumb_lru.retain(|p| p != &key);
                    self.thumb_lru.push_back(key.clone());
                    while self.thumb_lru.len() > MAX_THUMB_ITEMS {
                        if let Some(old) = self.thumb_lru.pop_front() {
                            self.thumbs.remove(&old);
                        }
                    }
                    return self.thumbs.get(&key).and_then(|o| o.as_ref());
                }
            }
            if !self.thumb_in_flight.contains(&key) {
                self.thumb_in_flight.insert(key.clone());
                let _ = self.thumb_tx.send(key.clone());
            }
        }
        self.thumbs.get(&key).and_then(|o| o.as_ref())
    }

    pub fn invalidate(&mut self, path: &Path) {
        let key = path.to_path_buf();
        if let Some(CacheEntry::Ready(old)) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.byte_size);
        }
        self.lru.retain(|p| p != &key);
        self.in_flight.remove(&key);
        self.thumbs.remove(&key);
        self.thumb_lru.retain(|p| p != &key);
        self.thumb_in_flight.remove(&key);
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
        self.lru.clear();
        self.total_bytes = 0;
        self.in_flight.clear();
        self.thumbs.clear();
        self.thumb_lru.clear();
        self.thumb_in_flight.clear();
    }

    pub fn cached_count(&self) -> usize {
        self.entries.len()
    }

    pub fn cached_mb(&self) -> f32 {
        self.total_bytes as f32 / (1024.0 * 1024.0)
    }

    fn touch_lru(&mut self, path: &PathBuf) {
        self.lru.retain(|p| p != path);
        self.lru.push_back(path.clone());
    }

    fn evict_if_needed(&mut self) {
        while (self.total_bytes > MAX_CACHE_BYTES || self.lru.len() > MAX_CACHE_ITEMS)
            && self.lru.len() > 2
        {
            if let Some(oldest) = self.lru.pop_front() {
                if let Some(CacheEntry::Ready(old)) = self.entries.remove(&oldest) {
                    self.total_bytes = self.total_bytes.saturating_sub(old.byte_size);
                }
            }
        }
    }
}

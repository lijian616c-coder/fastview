use acadrust::entities::{
    AttributeEntity, EntityType, Insert, MText, Solid, Text, TextHorizontalAlignment,
    TextVerticalAlignment,
};
use acadrust::io::dwg::DwgReadOptions;
use acadrust::io::dxf::DxfReaderConfiguration;
use acadrust::objects::ObjectType;
use acadrust::types::Color as AcadColor;
use acadrust::{CadDocument, DwgReader, DxfReader};
use crossbeam_channel::{unbounded, Receiver, Sender};
use egui::Color32;
use std::collections::HashMap;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

/// 防止极端损坏/巨型图纸撑爆内存的图元编译保护上限
const MAX_POLYLINES: usize = 500_000;
const MAX_TRIANGLES: usize = 300_000;
const MAX_TEXTS: usize = 120_000;
const MAX_POINTS: usize = 100_000;
const MAX_BLOCK_DEPTH: usize = 16;
const MAX_MINSERT_INSTANCES: usize = 4_096;

/// 判断路径是否为支持的 2D CAD 图纸（.dwg / .dxf）
pub fn is_cad(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.eq_ignore_ascii_case("dwg") || s.eq_ignore_ascii_case("dxf"))
        .unwrap_or(false)
}

/// 扫描同目录下的 CAD 图纸列表（自然排序）
pub fn scan_cad_siblings(target: &Path) -> (Vec<PathBuf>, usize) {
    let Some(parent) = target.parent() else {
        return (vec![target.to_path_buf()], 0);
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(parent)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_cad(p))
        .collect();

    if !files
        .iter()
        .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&target.to_string_lossy()))
        && target.is_file()
    {
        files.push(target.to_path_buf());
    }

    files.sort_by(|a, b| {
        let an = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let bn = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natord::compare_ignore_case(an, bn)
    });

    let idx = files
        .iter()
        .position(|p| p.to_string_lossy().eq_ignore_ascii_case(&target.to_string_lossy()))
        .unwrap_or(0);
    (files, idx)
}

/// CAD 图元色彩（显式记录 ACI 7 黑白自适应标记，完美支持经典黑底 / 白底反色）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CadColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub is_aci7: bool,
}

impl CadColor {
    pub const ACI7: Self = Self {
        r: 255,
        g: 255,
        b: 255,
        is_aci7: true,
    };

    /// 根据当前画布明暗背景计算高对比度屏幕颜色
    pub fn to_color32(self, light_bg: bool) -> Color32 {
        if self.is_aci7 {
            return if light_bg {
                Color32::from_rgb(20, 22, 28)
            } else {
                Color32::from_rgb(236, 240, 246)
            };
        }
        if light_bg {
            // 白底模式下适度压暗超高亮浅色（如纯黄/纯青），避免在白底上看不清
            let luma = 0.299 * self.r as f32 + 0.587 * self.g as f32 + 0.114 * self.b as f32;
            if luma > 185.0 {
                let k = 0.58_f32;
                return Color32::from_rgb(
                    (self.r as f32 * k) as u8,
                    (self.g as f32 * k) as u8,
                    (self.b as f32 * k) as u8,
                );
            }
        } else {
            // 黑底模式下避免极暗线条彻底隐形
            let luma = 0.299 * self.r as f32 + 0.587 * self.g as f32 + 0.114 * self.b as f32;
            if luma < 36.0 {
                return Color32::from_rgb(
                    self.r.saturating_add(75),
                    self.g.saturating_add(75),
                    self.b.saturating_add(75),
                );
            }
        }
        Color32::from_rgb(self.r, self.g, self.b)
    }
}

#[derive(Debug, Clone)]
pub struct CadLayerInfo {
    pub name: String,
    pub color: CadColor,
    pub visible: bool,
    pub default_visible: bool,
    pub frozen: bool,
    pub locked: bool,
    pub entity_count: usize,
}

#[derive(Debug, Clone)]
pub struct CadPolyline {
    pub layer_idx: u32,
    pub color: CadColor,
    pub points: Vec<[f64; 2]>,
    pub closed: bool,
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

#[derive(Debug, Clone)]
pub struct CadTriangle {
    pub layer_idx: u32,
    pub color: CadColor,
    pub pts: [[f64; 2]; 3],
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

#[derive(Debug, Clone)]
pub struct CadText {
    pub layer_idx: u32,
    pub color: CadColor,
    pub pos: [f64; 2],
    pub height: f64,
    /// 逆时针弧度
    pub rotation: f64,
    pub text: String,
    /// 0=左, 1=中, 2=右
    pub h_align: u8,
    /// 0=顶, 1=中, 2=底
    pub v_align: u8,
}

#[derive(Debug, Clone)]
pub struct CadPoint {
    pub layer_idx: u32,
    pub color: CadColor,
    pub pos: [f64; 2],
}

#[derive(Debug, Clone)]
pub struct CadSpace {
    pub name: String,
    pub polylines: Vec<CadPolyline>,
    pub triangles: Vec<CadTriangle>,
    pub texts: Vec<CadText>,
    pub points: Vec<CadPoint>,
    /// [min_x, min_y, max_x, max_y]
    pub bounds: Option<[f64; 4]>,
    pub entity_count: usize,
}

impl CadSpace {
    pub fn primitive_count(&self) -> usize {
        self.polylines.len() + self.triangles.len() + self.texts.len() + self.points.len()
    }

    /// 计算当前可见图层的精确包围盒（用于适应全图 / Zoom Extents）
    pub fn visible_bounds(&self, layers: &[CadLayerInfo]) -> Option<[f64; 4]> {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut any = false;

        let is_vis = |idx: u32| -> bool {
            layers
                .get(idx as usize)
                .map(|l| l.visible)
                .unwrap_or(true)
        };

        for p in &self.polylines {
            if !is_vis(p.layer_idx) {
                continue;
            }
            min_x = min_x.min(p.min_x);
            min_y = min_y.min(p.min_y);
            max_x = max_x.max(p.max_x);
            max_y = max_y.max(p.max_y);
            any = true;
        }
        for t in &self.triangles {
            if !is_vis(t.layer_idx) {
                continue;
            }
            min_x = min_x.min(t.min_x);
            min_y = min_y.min(t.min_y);
            max_x = max_x.max(t.max_x);
            max_y = max_y.max(t.max_y);
            any = true;
        }
        for tx in &self.texts {
            if !is_vis(tx.layer_idx) {
                continue;
            }
            min_x = min_x.min(tx.pos[0]);
            min_y = min_y.min(tx.pos[1]);
            max_x = max_x.max(tx.pos[0]);
            max_y = max_y.max(tx.pos[1]);
            any = true;
        }
        for pt in &self.points {
            if !is_vis(pt.layer_idx) {
                continue;
            }
            min_x = min_x.min(pt.pos[0]);
            min_y = min_y.min(pt.pos[1]);
            max_x = max_x.max(pt.pos[0]);
            max_y = max_y.max(pt.pos[1]);
            any = true;
        }

        if any && min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite() {
            Some([min_x, min_y, max_x, max_y])
        } else {
            self.bounds
        }
    }

    /// 测距端点捕捉：查找距离世界坐标 `(wx, wy)` 最近且在 `tol_world` 内的可见顶点
    pub fn snap_nearest_vertex(
        &self,
        layers: &[CadLayerInfo],
        wx: f64,
        wy: f64,
        tol_world: f64,
    ) -> Option<[f64; 2]> {
        let mut best: Option<[f64; 2]> = None;
        let mut best_d2 = tol_world * tol_world;

        let is_vis = |idx: u32| -> bool {
            layers
                .get(idx as usize)
                .map(|l| l.visible)
                .unwrap_or(true)
        };

        for p in &self.polylines {
            if !is_vis(p.layer_idx) {
                continue;
            }
            if wx < p.min_x - tol_world
                || wx > p.max_x + tol_world
                || wy < p.min_y - tol_world
                || wy > p.max_y + tol_world
            {
                continue;
            }
            // 对大段近似曲线仅检查首尾与间隔采样点，直线/多段线检查全部顶点
            let step = if p.points.len() > 24 {
                (p.points.len() / 16).max(1)
            } else {
                1
            };
            let mut check = |pt: [f64; 2]| {
                let dx = pt[0] - wx;
                let dy = pt[1] - wy;
                let d2 = dx * dx + dy * dy;
                if d2 < best_d2 {
                    best_d2 = d2;
                    best = Some(pt);
                }
            };
            let mut i = 0;
            while i < p.points.len() {
                check(p.points[i]);
                i += step;
            }
            if let Some(&last) = p.points.last() {
                check(last);
            }
        }

        for pt in &self.points {
            if !is_vis(pt.layer_idx) {
                continue;
            }
            let dx = pt.pos[0] - wx;
            let dy = pt.pos[1] - wy;
            let d2 = dx * dx + dy * dy;
            if d2 < best_d2 {
                best_d2 = d2;
                best = Some(pt.pos);
            }
        }

        best
    }
}

#[derive(Debug, Clone)]
pub struct CadDocumentView {
    pub doc_id: u64,
    pub path: PathBuf,
    pub file_size: u64,
    pub format_label: String,
    pub units_label: &'static str,
    pub layers: Vec<CadLayerInfo>,
    pub spaces: Vec<CadSpace>,
    pub total_entities: usize,
    pub recovered_warnings: usize,
    pub truncated: bool,
    pub load_ms: u64,
}

pub enum CadOpenOutcome {
    Opened(Box<CadDocumentView>),
    Error { doc_id: u64, message: String },
}

enum CadCmd {
    Open { doc_id: u64, path: PathBuf },
    Close,
}

/// 异步 CAD 解析与矢量编译后台引擎（不阻塞主 UI 渲染线程）
pub struct CadEngine {
    active_doc_id: Arc<AtomicU64>,
    cmd_tx: Sender<CadCmd>,
    reply_rx: Receiver<CadOpenOutcome>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl CadEngine {
    pub fn new() -> Self {
        let (cmd_tx, cmd_rx) = unbounded::<CadCmd>();
        let (reply_tx, reply_rx) = unbounded::<CadOpenOutcome>();
        let active_doc_id = Arc::new(AtomicU64::new(0));
        let repaint_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));

        let doc_id_clone = active_doc_id.clone();
        let ctx_clone = repaint_ctx.clone();
        thread::Builder::new()
            .name("fv-cad-worker".to_string())
            .spawn(move || {
                while let Ok(mut cmd) = cmd_rx.recv() {
                    // 快速连续切图时合并丢弃过期任务，仅解析最新图纸
                    while let Ok(newer) = cmd_rx.try_recv() {
                        cmd = newer;
                    }
                    match cmd {
                        CadCmd::Close => {}
                        CadCmd::Open { doc_id, path } => {
                            if doc_id != doc_id_clone.load(Ordering::SeqCst) {
                                continue;
                            }
                            let outcome = load_and_compile_cad(doc_id, &path);
                            if doc_id == doc_id_clone.load(Ordering::SeqCst) {
                                let _ = reply_tx.send(outcome);
                                if let Ok(guard) = ctx_clone.lock() {
                                    if let Some(ctx) = guard.as_ref() {
                                        ctx.request_repaint();
                                    }
                                }
                            }
                        }
                    }
                }
            })
            .ok();

        Self {
            active_doc_id,
            cmd_tx,
            reply_rx,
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

    pub fn open(&mut self, path: &Path) -> u64 {
        let doc_id = self.active_doc_id.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.cmd_tx.send(CadCmd::Open {
            doc_id,
            path: path.to_path_buf(),
        });
        doc_id
    }

    pub fn close(&mut self) {
        self.active_doc_id.fetch_add(1, Ordering::SeqCst);
        let _ = self.cmd_tx.send(CadCmd::Close);
    }

    pub fn poll(&mut self) -> Vec<CadOpenOutcome> {
        let mut out = Vec::new();
        let cur = self.active_doc_id.load(Ordering::SeqCst);
        while let Ok(ev) = self.reply_rx.try_recv() {
            let id = match &ev {
                CadOpenOutcome::Opened(v) => v.doc_id,
                CadOpenOutcome::Error { doc_id, .. } => *doc_id,
            };
            if id == cur {
                out.push(ev);
            }
        }
        out
    }
}

/// 2D 仿射变换矩阵（用于嵌套 INSERT 块参照精确变换）
#[derive(Debug, Clone, Copy)]
struct Mat2D {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
}

impl Mat2D {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    };

    #[inline]
    fn transform_pt(&self, x: f64, y: f64) -> [f64; 2] {
        [
            self.a * x + self.b * y + self.tx,
            self.c * x + self.d * y + self.ty,
        ]
    }

    #[inline]
    fn multiply(&self, rhs: &Self) -> Self {
        Self {
            a: self.a * rhs.a + self.b * rhs.c,
            b: self.a * rhs.b + self.b * rhs.d,
            c: self.c * rhs.a + self.d * rhs.c,
            d: self.c * rhs.b + self.d * rhs.d,
            tx: self.a * rhs.tx + self.b * rhs.ty + self.tx,
            ty: self.c * rhs.tx + self.d * rhs.ty + self.ty,
        }
    }

    fn from_insert(
        tx: f64,
        ty: f64,
        rot_rad: f64,
        sx: f64,
        sy: f64,
        base_x: f64,
        base_y: f64,
        mirror_x: bool,
    ) -> Self {
        let (sin, cos) = rot_rad.sin_cos();
        let eff_sx = if mirror_x { -sx } else { sx };
        // M = T(tx, ty) * R(rot) * S(eff_sx, sy) * T(-base_x, -base_y)
        let a = cos * eff_sx;
        let b = -sin * sy;
        let c = sin * eff_sx;
        let d = cos * sy;
        let final_tx = tx - (a * base_x + b * base_y);
        let final_ty = ty - (c * base_x + d * base_y);
        Self {
            a,
            b,
            c,
            d,
            tx: final_tx,
            ty: final_ty,
        }
    }

    #[inline]
    fn approx_scale(&self) -> f64 {
        let sx = (self.a * self.a + self.c * self.c).sqrt();
        let sy = (self.b * self.b + self.d * self.d).sqrt();
        (sx + sy) * 0.5
    }

    #[inline]
    fn rotation_angle(&self) -> f64 {
        self.c.atan2(self.a)
    }
}

/// 同步加载并编译 CAD 文件为轻量 2D 矢量场景（运行在后台工作线程或单元测试中）
pub fn load_and_compile_cad(doc_id: u64, path: &Path) -> CadOpenOutcome {
    let t0 = Instant::now();
    let file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);

    // 嗅探前 6 字节判断真实格式（兼容扩展名误改的 DWG/DXF）
    let mut magic = [0u8; 6];
    let is_dwg_magic = std::fs::File::open(path)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic))
        .map(|_| &magic[0..4] == b"AC10")
        .unwrap_or(false);

    let ext_is_dwg = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.eq_ignore_ascii_case("dwg"))
        .unwrap_or(false);

    let use_dwg = is_dwg_magic || ext_is_dwg;

    let (doc, format_prefix, recovered_warnings) = if use_dwg {
        let opts = DwgReadOptions {
            failsafe: true,
            skip_roundtrip_data: true,
            ..DwgReadOptions::default()
        };
        let mut reader = match DwgReader::from_file_with_options(path, opts) {
            Ok(r) => r,
            Err(e) => {
                return CadOpenOutcome::Error {
                    doc_id,
                    message: format!("无法打开 DWG 文件: {}", e),
                };
            }
        };
        match reader.read_with_stats() {
            Ok(outcome) => {
                let warns = outcome.stats.recovered_errors + outcome.stats.skipped_source_records;
                (outcome.document, "DWG", warns)
            }
            Err(e) => {
                return CadOpenOutcome::Error {
                    doc_id,
                    message: format!("DWG 解析失败: {}", e),
                };
            }
        }
    } else {
        let cfg = DxfReaderConfiguration {
            failsafe: true,
            default_encoding: Some("ANSI_936".to_string()),
        };
        let reader = match DxfReader::from_file(path) {
            Ok(r) => r.with_configuration(cfg),
            Err(e) => {
                return CadOpenOutcome::Error {
                    doc_id,
                    message: format!("无法打开 DXF 文件: {}", e),
                };
            }
        };
        match reader.read_with_stats() {
            Ok(outcome) => {
                let warns = outcome.stats.recovered_errors + outcome.stats.skipped_source_records;
                (outcome.document, "DXF", warns)
            }
            Err(e) => {
                return CadOpenOutcome::Error {
                    doc_id,
                    message: format!("DXF 解析失败: {}", e),
                };
            }
        }
    };

    let view = compile_document(
        doc_id,
        path,
        file_size,
        format_prefix,
        recovered_warnings,
        &doc,
        t0.elapsed().as_millis() as u64,
    );
    CadOpenOutcome::Opened(Box::new(view))
}

fn compile_document(
    doc_id: u64,
    path: &Path,
    file_size: u64,
    format_prefix: &str,
    recovered_warnings: usize,
    doc: &CadDocument,
    load_ms: u64,
) -> CadDocumentView {
    // 1. 构建图层索引表（保留图层原始顺序与开关/冻结/颜色状态）
    let mut layers: Vec<CadLayerInfo> = Vec::new();
    let mut layer_map: HashMap<String, u32> = HashMap::new();

    for l in doc.layers.iter() {
        let key = l.name.to_uppercase();
        if layer_map.contains_key(&key) {
            continue;
        }
        let idx = layers.len() as u32;
        layer_map.insert(key, idx);
        let default_vis = !l.flags.off && !l.flags.frozen;
        layers.push(CadLayerInfo {
            name: l.name.clone(),
            color: acad_color_to_cad(l.color).unwrap_or(CadColor::ACI7),
            visible: default_vis,
            default_visible: default_vis,
            frozen: l.flags.frozen,
            locked: l.flags.locked,
            entity_count: 0,
        });
    }

    if !layer_map.contains_key("0") {
        let idx = layers.len() as u32;
        layer_map.insert("0".to_string(), idx);
        layers.push(CadLayerInfo {
            name: "0".to_string(),
            color: CadColor::ACI7,
            visible: true,
            default_visible: true,
            frozen: false,
            locked: false,
            entity_count: 0,
        });
    }

    // 2. 收集全部空间（Model 优先，其次按 tab_order 排列的非空 Layout）
    let mut layout_blocks: Vec<(i16, String, String, bool)> = Vec::new();
    let mut seen_blocks: HashMap<String, bool> = HashMap::new();

    for obj in doc.objects.values() {
        if let ObjectType::Layout(layout) = obj {
            let block_name = doc
                .block_records
                .iter()
                .find(|br| br.handle == layout.block_record)
                .map(|br| br.name.clone());
            if let Some(bname) = block_name {
                let is_model = bname.eq_ignore_ascii_case("*Model_Space")
                    || layout.name.eq_ignore_ascii_case("Model");
                let key = bname.to_uppercase();
                if seen_blocks.insert(key, true).is_none() {
                    let display = if is_model {
                        "模型 (Model)".to_string()
                    } else {
                        layout.name.clone()
                    };
                    layout_blocks.push((layout.tab_order, display, bname, is_model));
                }
            }
        }
    }

    if !seen_blocks.contains_key("*MODEL_SPACE") {
        layout_blocks.push((
            -1000,
            "模型 (Model)".to_string(),
            "*Model_Space".to_string(),
            true,
        ));
    }
    // 按模型空间最前、其余按 tab_order 升序排列
    layout_blocks.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));

    let mut spaces: Vec<CadSpace> = Vec::new();
    let mut total_entities = 0usize;
    let mut any_truncated = false;

    for (_, display_name, block_name, is_model) in layout_blocks {
        let block_entities: Vec<&EntityType> = doc.entities_in_block(&block_name).collect();
        // 兼容极少数未将模型实体挂到 *Model_Space BlockRecord 的简化 DXF
        let use_fallback_all = is_model && block_entities.is_empty();
        let fallback_entities: Vec<&EntityType> = if use_fallback_all {
            doc.entities().collect()
        } else {
            Vec::new()
        };
        let slice: &[&EntityType] = if use_fallback_all {
            &fallback_entities
        } else {
            &block_entities
        };

        if !is_model && slice.is_empty() {
            continue;
        }

        let mut compiler = SpaceCompiler::new(doc, &mut layers, &mut layer_map);
        for ent in slice {
            compiler.compile_entity(ent, &Mat2D::IDENTITY, None, CadColor::ACI7, 0);
        }
        any_truncated |= compiler.truncated;
        total_entities += compiler.entity_count;

        let space = compiler.finish(display_name);
        if is_model || space.primitive_count() > 0 {
            spaces.push(space);
        }
    }

    // 如果所有图层默认都被关闭/冻结导致初始看不到任何图元，自动开启包含图元的图层兜底
    if let Some(first) = spaces.first() {
        let any_vis_poly = first
            .polylines
            .iter()
            .any(|p| layers.get(p.layer_idx as usize).map(|l| l.visible).unwrap_or(false));
        let any_vis_tri = first
            .triangles
            .iter()
            .any(|t| layers.get(t.layer_idx as usize).map(|l| l.visible).unwrap_or(false));
        if !any_vis_poly && !any_vis_tri && first.primitive_count() > 0 {
            for l in &mut layers {
                if l.entity_count > 0 {
                    l.visible = true;
                }
            }
        }
    }

    let format_label = format!("{} ({})", format_prefix, version_label(&doc.version));
    let units_label = units_label(doc.header.insertion_units);

    CadDocumentView {
        doc_id,
        path: path.to_path_buf(),
        file_size,
        format_label,
        units_label,
        layers,
        spaces,
        total_entities,
        recovered_warnings,
        truncated: any_truncated,
        load_ms,
    }
}

struct SpaceCompiler<'a> {
    doc: &'a CadDocument,
    layers: &'a mut Vec<CadLayerInfo>,
    layer_map: &'a mut HashMap<String, u32>,
    polylines: Vec<CadPolyline>,
    triangles: Vec<CadTriangle>,
    texts: Vec<CadText>,
    points: Vec<CadPoint>,
    entity_count: usize,
    truncated: bool,
}

impl<'a> SpaceCompiler<'a> {
    fn new(
        doc: &'a CadDocument,
        layers: &'a mut Vec<CadLayerInfo>,
        layer_map: &'a mut HashMap<String, u32>,
    ) -> Self {
        Self {
            doc,
            layers,
            layer_map,
            polylines: Vec::new(),
            triangles: Vec::new(),
            texts: Vec::new(),
            points: Vec::new(),
            entity_count: 0,
            truncated: false,
        }
    }

    fn resolve_layer(&mut self, raw_layer: &str, parent_layer: Option<u32>) -> u32 {
        // AutoCAD 规范：块内位于图层 "0" 的图元继承 INSERT 自身所在图层
        if let Some(p_idx) = parent_layer {
            if raw_layer.is_empty() || raw_layer == "0" {
                return p_idx;
            }
        }
        let name = if raw_layer.is_empty() { "0" } else { raw_layer };
        let key = name.to_uppercase();
        if let Some(&idx) = self.layer_map.get(&key) {
            return idx;
        }
        let idx = self.layers.len() as u32;
        self.layer_map.insert(key, idx);
        self.layers.push(CadLayerInfo {
            name: name.to_string(),
            color: CadColor::ACI7,
            visible: true,
            default_visible: true,
            frozen: false,
            locked: false,
            entity_count: 0,
        });
        idx
    }

    fn resolve_color(&self, raw: AcadColor, layer_idx: u32, block_color: CadColor) -> CadColor {
        match raw {
            AcadColor::ByLayer => self
                .layers
                .get(layer_idx as usize)
                .map(|l| l.color)
                .unwrap_or(CadColor::ACI7),
            AcadColor::ByBlock => block_color,
            other => acad_color_to_cad(other).unwrap_or(CadColor::ACI7),
        }
    }

    fn push_polyline(&mut self, layer_idx: u32, color: CadColor, pts: Vec<[f64; 2]>, closed: bool) {
        if pts.len() < 2 {
            return;
        }
        if self.polylines.len() >= MAX_POLYLINES {
            self.truncated = true;
            return;
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &[x, y] in &pts {
            if !x.is_finite() || !y.is_finite() {
                return;
            }
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        self.polylines.push(CadPolyline {
            layer_idx,
            color,
            points: pts,
            closed,
            min_x,
            min_y,
            max_x,
            max_y,
        });
    }

    fn push_triangle(&mut self, layer_idx: u32, color: CadColor, pts: [[f64; 2]; 3]) {
        if self.triangles.len() >= MAX_TRIANGLES {
            self.truncated = true;
            return;
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &[x, y] in &pts {
            if !x.is_finite() || !y.is_finite() {
                return;
            }
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        self.triangles.push(CadTriangle {
            layer_idx,
            color,
            pts,
            min_x,
            min_y,
            max_x,
            max_y,
        });
    }

    fn push_text(&mut self, text: CadText) {
        if text.text.trim().is_empty()
            || !text.pos[0].is_finite()
            || !text.pos[1].is_finite()
            || !text.height.is_finite()
            || text.height <= 0.0
        {
            return;
        }
        if self.texts.len() >= MAX_TEXTS {
            self.truncated = true;
            return;
        }
        self.texts.push(text);
    }

    fn push_point(&mut self, layer_idx: u32, color: CadColor, pos: [f64; 2]) {
        if !pos[0].is_finite() || !pos[1].is_finite() {
            return;
        }
        if self.points.len() >= MAX_POINTS {
            self.truncated = true;
            return;
        }
        self.points.push(CadPoint {
            layer_idx,
            color,
            pos,
        });
    }

    fn compile_entity(
        &mut self,
        entity: &EntityType,
        mat: &Mat2D,
        parent_layer: Option<u32>,
        block_color: CadColor,
        depth: usize,
    ) {
        if depth > MAX_BLOCK_DEPTH {
            return;
        }
        let common = entity.common();
        if common.invisible {
            return;
        }
        let layer_idx = self.resolve_layer(&common.layer, parent_layer);
        let color = self.resolve_color(common.color, layer_idx, block_color);

        if depth == 0 {
            self.entity_count += 1;
            if let Some(l) = self.layers.get_mut(layer_idx as usize) {
                l.entity_count += 1;
            }
        }

        match entity {
            EntityType::Line(line) => {
                let p0 = mat.transform_pt(line.start.x, line.start.y);
                let p1 = mat.transform_pt(line.end.x, line.end.y);
                self.push_polyline(layer_idx, color, vec![p0, p1], false);
            }
            EntityType::Circle(c) => {
                if !c.radius.is_finite() || c.radius <= 0.0 {
                    return;
                }
                let cx = if c.normal.z < 0.0 { -c.center.x } else { c.center.x };
                let cy = c.center.y;
                let segs = 64usize;
                let mut pts = Vec::with_capacity(segs);
                for i in 0..segs {
                    let a = (i as f64 / segs as f64) * 2.0 * PI;
                    pts.push(mat.transform_pt(cx + c.radius * a.cos(), cy + c.radius * a.sin()));
                }
                self.push_polyline(layer_idx, color, pts, true);
            }
            EntityType::Arc(arc) => {
                if !arc.radius.is_finite() || arc.radius <= 0.0 {
                    return;
                }
                let flip_x = arc.normal.z < 0.0;
                let cx = if flip_x { -arc.center.x } else { arc.center.x };
                let cy = arc.center.y;
                let mut sweep = (arc.end_angle - arc.start_angle) % (2.0 * PI);
                if sweep <= 1e-9 {
                    sweep += 2.0 * PI;
                }
                let segs = ((sweep / (2.0 * PI) * 64.0).ceil() as usize).clamp(8, 64);
                let mut pts = Vec::with_capacity(segs + 1);
                for i in 0..=segs {
                    let a = arc.start_angle + sweep * (i as f64 / segs as f64);
                    let lx = arc.radius * a.cos();
                    let ly = arc.radius * a.sin();
                    let wx = if flip_x { cx - lx } else { cx + lx };
                    pts.push(mat.transform_pt(wx, cy + ly));
                }
                self.push_polyline(layer_idx, color, pts, false);
            }
            EntityType::Ellipse(el) => {
                let maj_x = el.major_axis.x;
                let maj_y = el.major_axis.y;
                let ratio = el.minor_axis_ratio.abs();
                if !maj_x.is_finite() || !maj_y.is_finite() || !ratio.is_finite() {
                    return;
                }
                let nz_sign = if el.normal.z < 0.0 { -1.0 } else { 1.0 };
                let min_x = -maj_y * ratio * nz_sign;
                let min_y = maj_x * ratio * nz_sign;

                let mut sweep = el.end_parameter - el.start_parameter;
                if sweep <= 1e-9 {
                    sweep += 2.0 * PI;
                }
                let is_full = (sweep - 2.0 * PI).abs() < 1e-4;
                let segs = ((sweep / (2.0 * PI) * 64.0).ceil() as usize).clamp(12, 72);
                let count = if is_full { segs } else { segs + 1 };
                let mut pts = Vec::with_capacity(count);
                for i in 0..count {
                    let t = el.start_parameter + sweep * (i as f64 / segs as f64);
                    let (st, ct) = t.sin_cos();
                    let px = el.center.x + maj_x * ct + min_x * st;
                    let py = el.center.y + maj_y * ct + min_y * st;
                    pts.push(mat.transform_pt(px, py));
                }
                self.push_polyline(layer_idx, color, pts, is_full);
            }
            EntityType::Solid(s) => {
                self.compile_solid(s, layer_idx, color, mat);
            }
            EntityType::Face3D(f) => {
                let p = [
                    mat.transform_pt(f.first_corner.x, f.first_corner.y),
                    mat.transform_pt(f.second_corner.x, f.second_corner.y),
                    mat.transform_pt(f.third_corner.x, f.third_corner.y),
                    mat.transform_pt(f.fourth_corner.x, f.fourth_corner.y),
                ];
                if !f.invisible_edges.is_first_invisible() {
                    self.push_polyline(layer_idx, color, vec![p[0], p[1]], false);
                }
                if !f.invisible_edges.is_second_invisible() {
                    self.push_polyline(layer_idx, color, vec![p[1], p[2]], false);
                }
                if !f.invisible_edges.is_third_invisible() {
                    self.push_polyline(layer_idx, color, vec![p[2], p[3]], false);
                }
                if !f.invisible_edges.is_fourth_invisible() {
                    self.push_polyline(layer_idx, color, vec![p[3], p[0]], false);
                }
            }
            EntityType::Point(pt) => {
                let p = mat.transform_pt(pt.location.x, pt.location.y);
                self.push_point(layer_idx, color, p);
            }
            EntityType::Text(t) => {
                self.compile_text(t, layer_idx, color, mat);
            }
            EntityType::MText(mt) => {
                self.compile_mtext(mt, layer_idx, color, mat);
            }
            EntityType::AttributeEntity(attr) => {
                self.compile_attrib(attr, layer_idx, color, mat);
            }
            EntityType::Insert(ins) => {
                self.compile_insert(ins, mat, layer_idx, color, depth);
            }
            EntityType::Dimension(dim) => {
                let bname = &dim.base().block_name;
                let mut used_block = false;
                if !bname.is_empty() {
                    if let Some(br) = self.doc.block_records.get(bname) {
                        if !br.entity_handles.is_empty() {
                            used_block = true;
                            let ip = dim.base().insertion_point;
                            let dm = if ip.x.abs() > 1e-9 || ip.y.abs() > 1e-9 {
                                mat.multiply(&Mat2D {
                                    a: 1.0,
                                    b: 0.0,
                                    c: 0.0,
                                    d: 1.0,
                                    tx: ip.x,
                                    ty: ip.y,
                                })
                            } else {
                                *mat
                            };
                            for &eh in &br.entity_handles {
                                if let Some(child) = self.doc.get_entity(eh) {
                                    self.compile_entity(
                                        child,
                                        &dm,
                                        Some(layer_idx),
                                        color,
                                        depth + 1,
                                    );
                                }
                            }
                        }
                    }
                }
                if !used_block {
                    for sub in entity.explode() {
                        self.compile_entity(&sub, mat, Some(layer_idx), color, depth + 1);
                    }
                }
            }
            // 使用 acadrust 内置几何展开处理多段线（含圆弧凸度）、样条、填充、引线、表格、网格等
            EntityType::LwPolyline(_)
            | EntityType::Polyline2D(_)
            | EntityType::Polyline(_)
            | EntityType::Polyline3D(_)
            | EntityType::Hatch(_)
            | EntityType::MLine(_)
            | EntityType::Table(_)
            | EntityType::Wipeout(_)
            | EntityType::MultiLeader(_)
            | EntityType::Mesh(_)
            | EntityType::PolyfaceMesh(_)
            | EntityType::PolygonMesh(_)
            | EntityType::Region(_)
            | EntityType::Solid3D(_)
            | EntityType::Body(_)
            | EntityType::Surface(_) => {
                for sub in entity.explode() {
                    self.compile_entity(&sub, mat, Some(layer_idx), color, depth + 1);
                }
            }
            EntityType::Spline(_) | EntityType::Helix(_) | EntityType::Leader(_) => {
                for sub in entity.flatten() {
                    self.compile_entity(&sub, mat, Some(layer_idx), color, depth + 1);
                }
            }
            // 非可视辅助元素或暂不支持的 3D/OLE/代理容器安全跳过
            _ => {}
        }
    }

    fn compile_solid(&mut self, s: &Solid, layer_idx: u32, color: CadColor, mat: &Mat2D) {
        let p0 = mat.transform_pt(s.first_corner.x, s.first_corner.y);
        let p1 = mat.transform_pt(s.second_corner.x, s.second_corner.y);
        let p2 = mat.transform_pt(s.third_corner.x, s.third_corner.y);
        let p3 = mat.transform_pt(s.fourth_corner.x, s.fourth_corner.y);
        // AutoCAD SOLID 顶点顺序呈蝴蝶结排列：(0,1,2) 与 (1,3,2)
        self.push_triangle(layer_idx, color, [p0, p1, p2]);
        let same_34 = (p2[0] - p3[0]).abs() < 1e-9 && (p2[1] - p3[1]).abs() < 1e-9;
        if !same_34 {
            self.push_triangle(layer_idx, color, [p1, p3, p2]);
        }
    }

    fn compile_text(&mut self, t: &Text, layer_idx: u32, color: CadColor, mat: &Mat2D) {
        let use_align = t.alignment_point.is_some()
            && (t.horizontal_alignment != TextHorizontalAlignment::Left
                || t.vertical_alignment != TextVerticalAlignment::Baseline);
        let raw_pt = if use_align {
            t.alignment_point.unwrap_or(t.insertion_point)
        } else {
            t.insertion_point
        };
        let pos = mat.transform_pt(raw_pt.x, raw_pt.y);
        let h_align = match t.horizontal_alignment {
            TextHorizontalAlignment::Center | TextHorizontalAlignment::Middle => 1,
            TextHorizontalAlignment::Right => 2,
            _ => 0,
        };
        let v_align = match t.vertical_alignment {
            TextVerticalAlignment::Top => 0,
            TextVerticalAlignment::Middle => 1,
            _ => 2,
        };
        let cleaned = clean_cad_text(&t.value);
        self.push_text(CadText {
            layer_idx,
            color,
            pos,
            height: (t.height * mat.approx_scale()).abs().max(0.001),
            rotation: t.rotation + mat.rotation_angle(),
            text: cleaned,
            h_align,
            v_align,
        });
    }

    fn compile_mtext(&mut self, mt: &MText, layer_idx: u32, color: CadColor, mat: &Mat2D) {
        let pos = mat.transform_pt(mt.insertion_point.x, mt.insertion_point.y);
        let (h_align, v_align) = match mt.attachment_point {
            acadrust::entities::AttachmentPoint::TopLeft => (0, 0),
            acadrust::entities::AttachmentPoint::TopCenter => (1, 0),
            acadrust::entities::AttachmentPoint::TopRight => (2, 0),
            acadrust::entities::AttachmentPoint::MiddleLeft => (0, 1),
            acadrust::entities::AttachmentPoint::MiddleCenter => (1, 1),
            acadrust::entities::AttachmentPoint::MiddleRight => (2, 1),
            acadrust::entities::AttachmentPoint::BottomLeft => (0, 2),
            acadrust::entities::AttachmentPoint::BottomCenter => (1, 2),
            acadrust::entities::AttachmentPoint::BottomRight => (2, 2),
        };
        let cleaned = strip_mtext_formatting(&mt.value);
        self.push_text(CadText {
            layer_idx,
            color,
            pos,
            height: (mt.height * mat.approx_scale()).abs().max(0.001),
            rotation: mt.rotation + mat.rotation_angle(),
            text: cleaned,
            h_align,
            v_align,
        });
    }

    fn compile_attrib(
        &mut self,
        attr: &AttributeEntity,
        layer_idx: u32,
        color: CadColor,
        mat: &Mat2D,
    ) {
        if attr.flags.invisible {
            return;
        }
        let pos = mat.transform_pt(attr.insertion_point.x, attr.insertion_point.y);
        let cleaned = clean_cad_text(&attr.value);
        self.push_text(CadText {
            layer_idx,
            color,
            pos,
            height: (attr.height * mat.approx_scale()).abs().max(0.001),
            rotation: attr.rotation + mat.rotation_angle(),
            text: cleaned,
            h_align: 0,
            v_align: 2,
        });
    }

    fn compile_insert(
        &mut self,
        ins: &Insert,
        parent_mat: &Mat2D,
        ins_layer: u32,
        ins_color: CadColor,
        depth: usize,
    ) {
        if let Some(br) = self.doc.block_records.get(&ins.block_name) {
            let cols = (ins.column_count.max(1) as usize).min(256);
            let rows = (ins.row_count.max(1) as usize).min(256);
            let mirror_x = ins.normal.z < 0.0;
            let (sin_r, cos_r) = ins.rotation.sin_cos();

            let mut instances = 0usize;
            'grid: for r in 0..rows {
                for c in 0..cols {
                    if instances >= MAX_MINSERT_INSTANCES {
                        break 'grid;
                    }
                    instances += 1;

                    let local_dx = c as f64 * ins.column_spacing;
                    let local_dy = r as f64 * ins.row_spacing;
                    let off_x = local_dx * cos_r - local_dy * sin_r;
                    let off_y = local_dx * sin_r + local_dy * cos_r;

                    let local = Mat2D::from_insert(
                        ins.insert_point.x + off_x,
                        ins.insert_point.y + off_y,
                        ins.rotation,
                        ins.x_scale(),
                        ins.y_scale(),
                        br.base_point.x,
                        br.base_point.y,
                        mirror_x,
                    );
                    let combined = parent_mat.multiply(&local);

                    for &eh in &br.entity_handles {
                        if let Some(child) = self.doc.get_entity(eh) {
                            // 块定义内的 ATTDEF 模板不直接显示，由实际 ATTRIB 值取代
                            if matches!(child, EntityType::AttributeDefinition(_)) {
                                continue;
                            }
                            self.compile_entity(
                                child,
                                &combined,
                                Some(ins_layer),
                                ins_color,
                                depth + 1,
                            );
                        }
                    }
                }
            }
        }

        // 渲染块实例携带的属性文字（图框标题栏、房间编号、门窗编号等）
        for attr in &ins.attributes {
            if !attr.common.invisible && !attr.flags.invisible {
                let a_layer = self.resolve_layer(&attr.common.layer, Some(ins_layer));
                let a_color = self.resolve_color(attr.common.color, a_layer, ins_color);
                self.compile_attrib(attr, a_layer, a_color, parent_mat);
            }
        }
    }

    fn finish(self, name: String) -> CadSpace {
        let mut space = CadSpace {
            name,
            polylines: self.polylines,
            triangles: self.triangles,
            texts: self.texts,
            points: self.points,
            bounds: None,
            entity_count: self.entity_count,
        };
        space.bounds = space.visible_bounds(self.layers);
        space
    }
}

fn acad_color_to_cad(c: AcadColor) -> Option<CadColor> {
    match c {
        AcadColor::Index(7) => Some(CadColor::ACI7),
        AcadColor::Index(i) => {
            let (r, g, b) = c.rgb().unwrap_or_else(|| {
                if i == 7 {
                    (255, 255, 255)
                } else {
                    (200, 200, 200)
                }
            });
            Some(CadColor {
                r,
                g,
                b,
                is_aci7: false,
            })
        }
        AcadColor::Rgb { r, g, b } => Some(CadColor {
            r,
            g,
            b,
            is_aci7: false,
        }),
        _ => None,
    }
}

/// 清理单行 TEXT 中的 AutoCAD 特殊符号转义
pub fn clean_cad_text(raw: &str) -> String {
    let mut s = raw
        .replace("%%c", "Ø")
        .replace("%%C", "Ø")
        .replace("%%d", "°")
        .replace("%%D", "°")
        .replace("%%p", "±")
        .replace("%%P", "±")
        .replace("%%u", "")
        .replace("%%U", "")
        .replace("%%o", "")
        .replace("%%O", "")
        .replace("%%%", "%");
    s = decode_cad_unicode_escapes(&s);
    s.trim().to_string()
}

/// 解析多行 MTEXT 控制序列（字体/字高/颜色/堆叠分数/段落换行），输出整洁可读文本
pub fn strip_mtext_formatting(raw: &str) -> String {
    let decoded = decode_cad_unicode_escapes(raw);
    let chars: Vec<char> = decoded.chars().collect();
    let mut out = String::with_capacity(decoded.len());
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '{' || ch == '}' {
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            match next {
                'P' => {
                    out.push('\n');
                    i += 2;
                }
                '~' => {
                    out.push(' ');
                    i += 2;
                }
                '\\' | '{' | '}' => {
                    out.push(next);
                    i += 2;
                }
                'L' | 'l' | 'O' | 'o' | 'K' | 'k' => {
                    i += 2;
                }
                'S' => {
                    // 堆叠公差/分数：\S+0.02^-0.01; -> +0.02/-0.01
                    i += 2;
                    while i < chars.len() && chars[i] != ';' {
                        if chars[i] == '^' || chars[i] == '#' {
                            out.push('/');
                        } else {
                            out.push(chars[i]);
                        }
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == ';' {
                        i += 1;
                    }
                }
                'f' | 'F' | 'H' | 'W' | 'Q' | 'T' | 'A' | 'C' | 'c' | 'p' | 'X' => {
                    // 带分号结束的格式化参数：\fSimSun|b0|i0; / \H2.5x; / \C1;
                    i += 2;
                    while i < chars.len() && chars[i] != ';' {
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == ';' {
                        i += 1;
                    }
                }
                _ => {
                    i += 2;
                }
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }

    clean_cad_text(&out)
}

/// 解码 AutoCAD `\U+XXXX` 及 `\M+1XXXX` Unicode 转义
fn decode_cad_unicode_escapes(input: &str) -> String {
    if !input.contains("\\U+") && !input.contains("\\u+") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 7 <= bytes.len()
            && bytes[i] == b'\\'
            && (bytes[i + 1] == b'U' || bytes[i + 1] == b'u')
            && bytes[i + 2] == b'+'
        {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 3..i + 7]) {
                if let Ok(code) = u32::from_str_radix(hex, 16) {
                    if let Some(c) = char::from_u32(code) {
                        out.push(c);
                        i += 7;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn version_label(v: &acadrust::types::DxfVersion) -> String {
    let raw = format!("{:?}", v);
    match raw.as_str() {
        "AC1009" => "R12 / AC1009".to_string(),
        "AC1012" => "R13 / AC1012".to_string(),
        "AC1014" => "R14 / AC1014".to_string(),
        "AC1015" => "R2000 / AC1015".to_string(),
        "AC1018" => "R2004 / AC1018".to_string(),
        "AC1021" => "R2007 / AC1021".to_string(),
        "AC1024" => "R2010 / AC1024".to_string(),
        "AC1027" => "R2013 / AC1027".to_string(),
        "AC1032" => "R2018+ / AC1032".to_string(),
        other => other.to_string(),
    }
}

fn units_label(insunits: i16) -> &'static str {
    match insunits {
        1 => "in",
        2 => "ft",
        3 => "mi",
        4 => "mm",
        5 => "cm",
        6 => "m",
        7 => "km",
        8 => "μin",
        9 => "mil",
        10 => "yd",
        14 => "dm",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acadrust::{Circle, DwgWriter, DxfWriter, Layer, Line, Text};

    fn build_sample_doc() -> CadDocument {
        let mut doc = CadDocument::new();
        doc.header.insertion_units = 4; // mm

        let wall_layer = Layer::with_color("WALLS", AcadColor::RED);
        let _ = doc.layers.add(wall_layer);

        let mut l1 = Line::from_coords(0.0, 0.0, 0.0, 3600.0, 0.0, 0.0);
        l1.common.layer = "WALLS".to_string();
        l1.common.color = AcadColor::ByLayer;
        let _ = doc.add_entity(EntityType::Line(l1));

        let mut l2 = Line::from_coords(3600.0, 0.0, 0.0, 3600.0, 2400.0, 0.0);
        l2.common.layer = "WALLS".to_string();
        let _ = doc.add_entity(EntityType::Line(l2));

        let mut c = Circle::from_coords(1800.0, 1200.0, 0.0, 450.0);
        c.common.color = AcadColor::CYAN;
        let _ = doc.add_entity(EntityType::Circle(c));

        let mut tx = Text::with_value("客厅 3600x2400 %%C450", acadrust::Vector3::new(1500.0, 1200.0, 0.0));
        tx.height = 180.0;
        let _ = doc.add_entity(EntityType::Text(tx));

        doc
    }

    #[test]
    fn test_mtext_and_symbols() {
        assert_eq!(clean_cad_text("%%C25 %%P0.1 90%%D"), "Ø25 ±0.1 90°");
        assert_eq!(
            strip_mtext_formatting(r"{\fSimSun|b0|i0;\H2.5x;轴线 A\P标高 \S+0.02^-0.01;}"),
            "轴线 A\n标高 +0.02/-0.01"
        );
        assert_eq!(decode_cad_unicode_escapes(r"\U+4E2D\U+6587"), "中文");
    }

    #[test]
    fn test_compile_real_dxf_and_binary_dwg() {
        let doc = build_sample_doc();
        let dxf_path = std::env::temp_dir().join("fastview_cad_test.dxf");
        let dwg_path = std::env::temp_dir().join("fastview_cad_test.dwg");

        DxfWriter::new(&doc)
            .write_to_file(&dxf_path)
            .expect("write test dxf");
        DwgWriter::write_to_file(&dwg_path, &doc).expect("write test dwg");

        for (label, path) in [("DXF", &dxf_path), ("DWG", &dwg_path)] {
            match load_and_compile_cad(1, path) {
                CadOpenOutcome::Opened(view) => {
                    assert!(
                        view.format_label.starts_with(label),
                        "expected {} label, got {}",
                        label,
                        view.format_label
                    );
                    assert_eq!(view.units_label, "mm");
                    assert!(!view.spaces.is_empty(), "{} should have model space", label);
                    let model = &view.spaces[0];
                    assert!(
                        model.polylines.len() >= 3,
                        "{} should compile lines + circle, got {}",
                        label,
                        model.polylines.len()
                    );
                    assert!(
                        model.texts.iter().any(|t| t.text.contains("Ø450")),
                        "{} should clean CAD symbols in text",
                        label
                    );
                    let b = model.bounds.expect("bounds should exist");
                    assert!((b[0] - 0.0).abs() < 1.0 && (b[2] - 3600.0).abs() < 1.0);
                    // 验证端点捕捉准确命中 (3600, 0)
                    let snap = model
                        .snap_nearest_vertex(&view.layers, 3592.0, 5.0, 20.0)
                        .expect("should snap to wall corner");
                    assert!((snap[0] - 3600.0).abs() < 1e-6 && snap[1].abs() < 1e-6);
                }
                CadOpenOutcome::Error { message, .. } => {
                    panic!("{} failed to open: {}", label, message);
                }
            }
        }

        let _ = std::fs::remove_file(&dxf_path);
        let _ = std::fs::remove_file(&dwg_path);
    }
}

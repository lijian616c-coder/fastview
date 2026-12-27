//! 纯 Rust 2D CAD (DWG / DXF) 极速矢量蓝图缩略图渲染器
//! 使用 acadrust 内存流解析 + tiny_skia 抗锯齿光栅化，无外部依赖、零临时文件。

use acadrust::entities::EntityType;
use acadrust::io::dwg::DwgReadOptions;
use acadrust::types::Color as AcadColor;
use acadrust::{CadDocument, DwgReader, DxfReader};
use resvg::tiny_skia::{Color, Paint, PathBuilder, Pixmap, Stroke, Transform};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::io::Cursor;

const MAX_POLYLINES: usize = 60_000;
const MAX_BLOCK_DEPTH: usize = 4;

struct Poly {
    pts: Vec<[f64; 2]>,
    closed: bool,
    rgb: [u8; 3],
}

#[derive(Clone, Copy)]
struct Xform2D {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
}

impl Xform2D {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    };

    fn apply(&self, x: f64, y: f64) -> [f64; 2] {
        [
            self.a * x + self.b * y + self.tx,
            self.c * x + self.d * y + self.ty,
        ]
    }

    fn compose(&self, child: &Self) -> Self {
        Self {
            a: self.a * child.a + self.b * child.c,
            b: self.a * child.b + self.b * child.d,
            c: self.c * child.a + self.d * child.c,
            d: self.c * child.b + self.d * child.d,
            tx: self.a * child.tx + self.b * child.ty + self.tx,
            ty: self.c * child.tx + self.d * child.ty + self.ty,
        }
    }
}

pub fn is_dwg_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 6 && &bytes[..4] == b"AC10" && bytes[4].is_ascii_digit() && bytes[5].is_ascii_digit()
}

pub fn is_dxf_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"AutoCAD Binary DXF") {
        return true;
    }
    let head_len = bytes.len().min(2048);
    let Ok(head) = std::str::from_utf8(&bytes[..head_len]) else {
        return false;
    };
    let trimmed = head.trim_start_matches('\u{feff}').trim_start();
    (trimmed.starts_with("0\r\nSECTION") || trimmed.starts_with("0\nSECTION"))
        || (trimmed.starts_with("999") && head.contains("SECTION"))
        || (trimmed.starts_with("0") && head.contains("SECTION") && head.contains("ENTITIES"))
}

pub fn render_cad_thumbnail(bytes: &[u8], max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let doc = if is_dwg_magic(bytes) {
        let mut opts = DwgReadOptions::default();
        opts.failsafe = true;
        let mut reader = DwgReader::from_stream_with_options(Cursor::new(bytes), opts);
        reader.read().map_err(|e| format!("DWG 解析失败: {}", e))?
    } else if is_dxf_magic(bytes) {
        let reader = DxfReader::from_reader(Cursor::new(bytes.to_vec()))
            .map_err(|e| format!("DXF 打开失败: {}", e))?;
        reader.read().map_err(|e| format!("DXF 解析失败: {}", e))?
    } else {
        return Err("非 CAD 图纸格式".to_string());
    };

    render_doc(&doc, max_dim)
}

fn render_doc(doc: &CadDocument, max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let mut layer_colors: HashMap<String, [u8; 3]> = HashMap::new();
    let mut hidden_layers: HashMap<String, bool> = HashMap::new();
    for layer in doc.layers.iter() {
        let key = layer.name.to_ascii_lowercase();
        let hidden = layer.flags.off || layer.flags.frozen;
        hidden_layers.insert(key.clone(), hidden);
        layer_colors.insert(key, resolve_acad_color(layer.color, [232, 238, 246]));
    }

    let model_entities: Vec<&EntityType> = doc.entities_in_block("*Model_Space").collect();
    let fallback_entities: Vec<&EntityType> = if model_entities.is_empty() {
        doc.entities().collect()
    } else {
        Vec::new()
    };
    let slice: &[&EntityType] = if model_entities.is_empty() {
        &fallback_entities
    } else {
        &model_entities
    };

    let mut polys: Vec<Poly> = Vec::with_capacity(1024);
    for ent in slice {
        if polys.len() >= MAX_POLYLINES {
            break;
        }
        collect_entity(
            doc,
            ent,
            &Xform2D::IDENTITY,
            [232, 238, 246],
            &layer_colors,
            &hidden_layers,
            0,
            &mut polys,
        );
    }

    if polys.is_empty() {
        return Err("CAD 图纸无可渲染几何图元".to_string());
    }

    // 计算稳健包围盒（过滤极端异常孤立点）
    let mut xs = Vec::with_capacity(polys.len() * 2);
    let mut ys = Vec::with_capacity(polys.len() * 2);
    for p in &polys {
        for &[x, y] in &p.pts {
            if x.is_finite() && y.is_finite() && x.abs() < 1e12 && y.abs() < 1e12 {
                xs.push(x);
                ys.push(y);
            }
        }
    }
    if xs.is_empty() || ys.is_empty() {
        return Err("CAD 坐标无有效范围".to_string());
    }

    xs.sort_by(|a, b| a.total_cmp(b));
    ys.sort_by(|a, b| a.total_cmp(b));
    let n = xs.len();
    let (min_x, max_x, min_y, max_y) = if n >= 40 {
        let full_w = (xs[n - 1] - xs[0]).max(1e-9);
        let full_h = (ys[n - 1] - ys[0]).max(1e-9);
        let lo = n / 100;
        let hi = n - 1 - lo;
        let core_w = (xs[hi] - xs[lo]).max(1e-9);
        let core_h = (ys[hi] - ys[lo]).max(1e-9);
        if full_w > core_w * 8.0 || full_h > core_h * 8.0 {
            (xs[lo], xs[hi], ys[lo], ys[hi])
        } else {
            (xs[0], xs[n - 1], ys[0], ys[n - 1])
        }
    } else {
        (xs[0], xs[n - 1], ys[0], ys[n - 1])
    };

    let world_w = (max_x - min_x).max(1e-6);
    let world_h = (max_y - min_y).max(1e-6);

    let side = max_dim.clamp(64, 1024);
    let aspect = (world_w / world_h).clamp(0.45, 2.2);
    let (img_w, img_h) = if aspect >= 1.0 {
        (side, ((side as f64) / aspect).round().max(48.0) as u32)
    } else {
        (((side as f64) * aspect).round().max(48.0) as u32, side)
    };

    let mut pixmap =
        Pixmap::new(img_w, img_h).ok_or_else(|| "无法分配 CAD 缩略图画布".to_string())?;
    // 经典深邃蓝图底色 (#141820)
    pixmap.fill(Color::from_rgba8(20, 24, 32, 255));

    let pad = (img_w.min(img_h) as f64 * 0.08).max(6.0);
    let avail_w = (img_w as f64 - pad * 2.0).max(1.0);
    let avail_h = (img_h as f64 - pad * 2.0).max(1.0);
    let scale = (avail_w / world_w).min(avail_h / world_h);
    let ox = pad + (avail_w - world_w * scale) * 0.5;
    let oy = pad + (avail_h - world_h * scale) * 0.5;

    let mut stroke = Stroke::default();
    stroke.width = if side >= 200 { 1.25 } else { 1.0 };

    let mut paint = Paint::default();
    paint.anti_alias = true;

    for poly in &polys {
        if poly.pts.len() < 2 {
            continue;
        }
        let mut pb = PathBuilder::new();
        let mut started = false;
        for &[wx, wy] in &poly.pts {
            if !wx.is_finite() || !wy.is_finite() {
                continue;
            }
            let sx = (ox + (wx - min_x) * scale) as f32;
            let sy = ((img_h as f64) - (oy + (wy - min_y) * scale)) as f32;
            if !started {
                pb.move_to(sx, sy);
                started = true;
            } else {
                pb.line_to(sx, sy);
            }
        }
        if !started {
            continue;
        }
        if poly.closed {
            pb.close();
        }
        if let Some(path) = pb.finish() {
            paint.set_color_rgba8(poly.rgb[0], poly.rgb[1], poly.rgb[2], 255);
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    // 淡灰细边框提升资源管理器白色背景下的视觉层次
    let mut border_pb = PathBuilder::new();
    let bw = img_w as f32 - 0.5;
    let bh = img_h as f32 - 0.5;
    border_pb.move_to(0.5, 0.5);
    border_pb.line_to(bw, 0.5);
    border_pb.line_to(bw, bh);
    border_pb.line_to(0.5, bh);
    border_pb.close();
    if let Some(bp) = border_pb.finish() {
        let mut bstroke = Stroke::default();
        bstroke.width = 1.0;
        paint.set_color_rgba8(52, 64, 84, 255);
        pixmap.stroke_path(&bp, &paint, &bstroke, Transform::identity(), None);
    }

    Ok((img_w, img_h, pixmap.take()))
}

#[allow(clippy::too_many_arguments)]
fn collect_entity(
    doc: &CadDocument,
    ent: &EntityType,
    xf: &Xform2D,
    block_rgb: [u8; 3],
    layer_colors: &HashMap<String, [u8; 3]>,
    hidden_layers: &HashMap<String, bool>,
    depth: usize,
    out: &mut Vec<Poly>,
) {
    if out.len() >= MAX_POLYLINES || depth > MAX_BLOCK_DEPTH + 2 {
        return;
    }
    let common = ent.common();
    if common.invisible {
        return;
    }
    let layer_key = common.layer.to_ascii_lowercase();
    if hidden_layers.get(&layer_key).copied().unwrap_or(false) {
        return;
    }
    let layer_rgb = layer_colors
        .get(&layer_key)
        .copied()
        .unwrap_or([232, 238, 246]);
    let rgb = match common.color {
        AcadColor::ByLayer => layer_rgb,
        AcadColor::ByBlock => block_rgb,
        other => resolve_acad_color(other, layer_rgb),
    };

    match ent {
        EntityType::Line(l) => {
            out.push(Poly {
                pts: vec![xf.apply(l.start.x, l.start.y), xf.apply(l.end.x, l.end.y)],
                closed: false,
                rgb,
            });
        }
        EntityType::Circle(c) => {
            let r = c.radius.abs();
            if r.is_finite() && r > 1e-9 {
                let cx = if c.normal.z < 0.0 { -c.center.x } else { c.center.x };
                let cy = c.center.y;
                let segs = 32usize;
                let mut pts = Vec::with_capacity(segs);
                for i in 0..segs {
                    let a = (i as f64) * 2.0 * PI / (segs as f64);
                    pts.push(xf.apply(cx + r * a.cos(), cy + r * a.sin()));
                }
                out.push(Poly {
                    pts,
                    closed: true,
                    rgb,
                });
            }
        }
        EntityType::Arc(arc) => {
            let r = arc.radius.abs();
            if r.is_finite() && r > 1e-9 {
                let flip_x = arc.normal.z < 0.0;
                let cx = if flip_x { -arc.center.x } else { arc.center.x };
                let cy = arc.center.y;
                let mut sweep = (arc.end_angle - arc.start_angle) % (2.0 * PI);
                if sweep <= 1e-9 {
                    sweep += 2.0 * PI;
                }
                let segs = ((sweep / (2.0 * PI) * 32.0).ceil() as usize).clamp(4, 36);
                let mut pts = Vec::with_capacity(segs + 1);
                for i in 0..=segs {
                    let a = arc.start_angle + sweep * (i as f64) / (segs as f64);
                    let lx = r * a.cos();
                    let ly = r * a.sin();
                    let wx = if flip_x { cx - lx } else { cx + lx };
                    pts.push(xf.apply(wx, cy + ly));
                }
                out.push(Poly {
                    pts,
                    closed: false,
                    rgb,
                });
            }
        }
        EntityType::Ellipse(el) => {
            let mx = el.major_axis.x;
            let my = el.major_axis.y;
            let ratio = el.minor_axis_ratio.abs();
            let nz_sign = if el.normal.z < 0.0 { -1.0 } else { 1.0 };
            let nx = -my * ratio * nz_sign;
            let ny = mx * ratio * nz_sign;
            let mut sweep = el.end_parameter - el.start_parameter;
            if sweep <= 1e-9 {
                sweep += 2.0 * PI;
            }
            let segs = 32usize;
            let mut pts = Vec::with_capacity(segs + 1);
            for i in 0..=segs {
                let t = el.start_parameter + sweep * (i as f64) / (segs as f64);
                let x = el.center.x + mx * t.cos() + nx * t.sin();
                let y = el.center.y + my * t.cos() + ny * t.sin();
                pts.push(xf.apply(x, y));
            }
            out.push(Poly {
                pts,
                closed: (sweep - 2.0 * PI).abs() < 1e-3,
                rgb,
            });
        }
        EntityType::Solid(s) => {
            let pts = vec![
                xf.apply(s.first_corner.x, s.first_corner.y),
                xf.apply(s.second_corner.x, s.second_corner.y),
                xf.apply(s.fourth_corner.x, s.fourth_corner.y),
                xf.apply(s.third_corner.x, s.third_corner.y),
            ];
            out.push(Poly {
                pts,
                closed: true,
                rgb,
            });
        }
        EntityType::Face3D(f) => {
            let pts = vec![
                xf.apply(f.first_corner.x, f.first_corner.y),
                xf.apply(f.second_corner.x, f.second_corner.y),
                xf.apply(f.third_corner.x, f.third_corner.y),
                xf.apply(f.fourth_corner.x, f.fourth_corner.y),
            ];
            out.push(Poly {
                pts,
                closed: true,
                rgb,
            });
        }
        EntityType::LwPolyline(_)
        | EntityType::Polyline2D(_)
        | EntityType::Polyline(_)
        | EntityType::Polyline3D(_)
        | EntityType::Hatch(_)
        | EntityType::MLine(_)
        | EntityType::Table(_)
        | EntityType::MultiLeader(_) => {
            for sub in ent.explode() {
                if out.len() >= MAX_POLYLINES {
                    break;
                }
                collect_entity(
                    doc,
                    &sub,
                    xf,
                    rgb,
                    layer_colors,
                    hidden_layers,
                    depth + 1,
                    out,
                );
            }
        }
        EntityType::Spline(_) | EntityType::Helix(_) | EntityType::Leader(_) => {
            for sub in ent.flatten() {
                if out.len() >= MAX_POLYLINES {
                    break;
                }
                collect_entity(
                    doc,
                    &sub,
                    xf,
                    rgb,
                    layer_colors,
                    hidden_layers,
                    depth + 1,
                    out,
                );
            }
        }
        EntityType::Insert(ins) if depth < MAX_BLOCK_DEPTH => {
            if let Some(br) = doc.block_records.get(&ins.block_name) {
                let (sin_r, cos_r) = ins.rotation.sin_cos();
                let sx = ins.x_scale();
                let sy = ins.y_scale();
                let bx = br.base_point.x;
                let by = br.base_point.y;
                let a = cos_r * sx;
                let b = -sin_r * sy;
                let c = sin_r * sx;
                let d = cos_r * sy;
                let local = Xform2D {
                    a,
                    b,
                    c,
                    d,
                    tx: ins.insert_point.x - (a * bx + b * by),
                    ty: ins.insert_point.y - (c * bx + d * by),
                };
                let next_xf = xf.compose(&local);
                for &eh in &br.entity_handles {
                    if out.len() >= MAX_POLYLINES {
                        break;
                    }
                    if let Some(sub) = doc.get_entity(eh) {
                        if matches!(sub, EntityType::AttributeDefinition(_)) {
                            continue;
                        }
                        collect_entity(
                            doc,
                            sub,
                            &next_xf,
                            rgb,
                            layer_colors,
                            hidden_layers,
                            depth + 1,
                            out,
                        );
                    }
                }
            }
        }
        _ => {}
    }
}

fn resolve_acad_color(c: AcadColor, fallback: [u8; 3]) -> [u8; 3] {
    match c {
        AcadColor::Rgb { r, g, b } => brighten_for_dark_bg([r, g, b]),
        AcadColor::Index(idx) => match idx {
            1 => [255, 92, 92],
            2 => [255, 224, 96],
            3 => [98, 232, 132],
            4 => [90, 224, 240],
            5 => [110, 160, 255],
            6 => [236, 128, 246],
            7 => [234, 240, 248],
            8 => [146, 156, 172],
            9 => [190, 198, 212],
            _ => {
                let (r, g, b) = c.rgb().unwrap_or((220, 228, 240));
                brighten_for_dark_bg([r, g, b])
            }
        },
        _ => fallback,
    }
}

fn brighten_for_dark_bg([r, g, b]: [u8; 3]) -> [u8; 3] {
    let luma = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    if luma < 48.0 {
        [
            r.saturating_add(95),
            g.saturating_add(95),
            b.saturating_add(95),
        ]
    } else {
        [r, g, b]
    }
}

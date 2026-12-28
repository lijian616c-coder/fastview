use crate::video_rescue::{
    self, ActiveVirtualStream, RescuePlan, StreamRegistry, VideoPlayMode, VideoProbeReport,
};
use eframe::glow::{self, HasContext as _};
use egui::{ColorImage, TextureFilter, TextureHandle, TextureId, TextureOptions};
use libloading::Library;
use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

/// 支持的全部主流及专业视频封装格式（通过 libmpv + FFmpeg 引擎全格式硬解）
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mpg", "mpeg", "mpe", "mp2", "ts", "mts", "m2ts", "mkv", "mov", "avi", "wmv",
    "asf", "flv", "f4v", "webm", "rmvb", "rm", "3gp", "3g2", "vob", "ogv", "mxf", "divx",
];

/// 判断目标路径是否为视频文件（包含标准视频扩展名、下载临时后缀与容器魔数嗅探）
pub fn is_video(path: &Path) -> bool {
    video_rescue::is_video_or_partial(path)
}

/// 扫描同目录下的视频文件列表（自然排序，兼容未下载完的 .!qb / .part / .crdownload / .xltd 等）
pub fn scan_video_siblings(target: &Path) -> (Vec<PathBuf>, usize) {
    let Some(parent) = target.parent() else {
        return (vec![target.to_path_buf()], 0);
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(parent)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && video_rescue::is_video_by_name(p))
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

pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "00:00".to_string();
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{:02}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

// ============================================================================
// libmpv C ABI 精确定义（严格对齐 mpv/client.h & mpv/render.h & mpv/render_gl.h）
// ============================================================================

#[repr(C)]
struct MpvHandle {
    _unused: [u8; 0],
}

#[repr(C)]
struct MpvRenderContext {
    _unused: [u8; 0],
}

const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_DOUBLE: c_int = 5;

const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_EVENT_FILE_LOADED: c_int = 8;
const MPV_EVENT_VIDEO_RECONFIG: c_int = 17;
const MPV_EVENT_AUDIO_RECONFIG: c_int = 18;
const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;

const MPV_END_FILE_REASON_ERROR: c_int = 4;
const MPV_ERROR_LOADING_FAILED: c_int = -13;

const MPV_RENDER_PARAM_INVALID: c_int = 0;
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
const MPV_RENDER_PARAM_OPENGL_FBO: c_int = 3;
const MPV_RENDER_PARAM_FLIP_Y: c_int = 4;
const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
const MPV_RENDER_PARAM_SW_SIZE: c_int = 17;
const MPV_RENDER_PARAM_SW_FORMAT: c_int = 18;
const MPV_RENDER_PARAM_SW_STRIDE: c_int = 19;
const MPV_RENDER_PARAM_SW_POINTER: c_int = 20;
const MPV_RENDER_PARAM_RENDERER: c_int = 23;

const MPV_RENDER_UPDATE_FRAME: u64 = 1;

#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventEndFile {
    reason: c_int,
    error: c_int,
    playlist_entry_id: i64,
    playlist_insert_id: i64,
    playlist_insert_num_entries: c_int,
}

#[repr(C)]
struct MpvRenderParam {
    param_type: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvOpenGlInitParams {
    get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
struct MpvOpenGlFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

#[repr(C)]
struct MpvStreamCbInfo {
    cookie: *mut c_void,
    read_fn: Option<unsafe extern "C" fn(*mut c_void, *mut c_char, u64) -> i64>,
    seek_fn: Option<unsafe extern "C" fn(*mut c_void, i64) -> i64>,
    size_fn: Option<unsafe extern "C" fn(*mut c_void) -> i64>,
    close_fn: Option<unsafe extern "C" fn(*mut c_void)>,
    cancel_fn: Option<unsafe extern "C" fn(*mut c_void)>,
}

type FnMpvStreamCbOpenRo =
    unsafe extern "C" fn(*mut c_void, *mut c_char, *mut MpvStreamCbInfo) -> c_int;
type FnMpvStreamCbAddRo =
    unsafe extern "C" fn(*mut MpvHandle, *const c_char, *mut c_void, FnMpvStreamCbOpenRo) -> c_int;

type FnMpvCreate = unsafe extern "C" fn() -> *mut MpvHandle;
type FnMpvInitialize = unsafe extern "C" fn(*mut MpvHandle) -> c_int;
type FnMpvTerminateDestroy = unsafe extern "C" fn(*mut MpvHandle);
type FnMpvSetOptionString =
    unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
type FnMpvCommand = unsafe extern "C" fn(*mut MpvHandle, *const *const c_char) -> c_int;
type FnMpvSetProperty =
    unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnMpvSetPropertyString =
    unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
type FnMpvGetProperty =
    unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnMpvGetPropertyString = unsafe extern "C" fn(*mut MpvHandle, *const c_char) -> *mut c_char;
type FnMpvFree = unsafe extern "C" fn(*mut c_void);
type FnMpvWaitEvent = unsafe extern "C" fn(*mut MpvHandle, c_double) -> *mut MpvEvent;
type FnMpvErrorString = unsafe extern "C" fn(c_int) -> *const c_char;

type FnMpvRenderContextCreate = unsafe extern "C" fn(
    *mut *mut MpvRenderContext,
    *mut MpvHandle,
    *mut MpvRenderParam,
) -> c_int;
type FnMpvRenderContextSetUpdateCallback = unsafe extern "C" fn(
    *mut MpvRenderContext,
    Option<unsafe extern "C" fn(*mut c_void)>,
    *mut c_void,
);
type FnMpvRenderContextUpdate = unsafe extern "C" fn(*mut MpvRenderContext) -> u64;
type FnMpvRenderContextRender =
    unsafe extern "C" fn(*mut MpvRenderContext, *mut MpvRenderParam) -> c_int;
type FnMpvRenderContextReportSwap = unsafe extern "C" fn(*mut MpvRenderContext);
type FnMpvRenderContextFree = unsafe extern "C" fn(*mut MpvRenderContext);

struct MpvApi {
    _lib: Library,
    create: FnMpvCreate,
    initialize: FnMpvInitialize,
    terminate_destroy: FnMpvTerminateDestroy,
    set_option_string: FnMpvSetOptionString,
    command: FnMpvCommand,
    set_property: FnMpvSetProperty,
    set_property_string: FnMpvSetPropertyString,
    get_property: FnMpvGetProperty,
    get_property_string: FnMpvGetPropertyString,
    free: FnMpvFree,
    wait_event: FnMpvWaitEvent,
    error_string: FnMpvErrorString,
    render_context_create: FnMpvRenderContextCreate,
    render_context_set_update_callback: FnMpvRenderContextSetUpdateCallback,
    render_context_update: FnMpvRenderContextUpdate,
    render_context_render: FnMpvRenderContextRender,
    render_context_report_swap: FnMpvRenderContextReportSwap,
    render_context_free: FnMpvRenderContextFree,
    stream_cb_add_ro: Option<FnMpvStreamCbAddRo>,
}

impl MpvApi {
    fn load() -> Result<Self, String> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("libmpv-2.dll"));
                candidates.push(dir.join("mpv-2.dll"));
            }
        }
        candidates.push(PathBuf::from("libmpv-2.dll"));
        candidates.push(PathBuf::from("mpv-2.dll"));

        let mut loaded: Option<Library> = None;
        for cand in &candidates {
            if let Ok(lib) = unsafe { Library::new(cand) } {
                loaded = Some(lib);
                break;
            }
        }

        let lib = loaded.ok_or_else(|| {
            "未找到视频解码内核 libmpv-2.dll。\n请下载完整便携包 fastview-windows-x64.zip，或将 libmpv-2.dll 放在 fastview.exe 同级目录下。"
                .to_string()
        })?;

        unsafe {
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let s: libloading::Symbol<$ty> = lib
                        .get($name)
                        .map_err(|e| format!("libmpv 缺少符号 {:?}: {}", $name, e))?;
                    *s
                }};
            }

            Ok(Self {
                create: sym!(b"mpv_create\0", FnMpvCreate),
                initialize: sym!(b"mpv_initialize\0", FnMpvInitialize),
                terminate_destroy: sym!(b"mpv_terminate_destroy\0", FnMpvTerminateDestroy),
                set_option_string: sym!(b"mpv_set_option_string\0", FnMpvSetOptionString),
                command: sym!(b"mpv_command\0", FnMpvCommand),
                set_property: sym!(b"mpv_set_property\0", FnMpvSetProperty),
                set_property_string: sym!(b"mpv_set_property_string\0", FnMpvSetPropertyString),
                get_property: sym!(b"mpv_get_property\0", FnMpvGetProperty),
                get_property_string: sym!(b"mpv_get_property_string\0", FnMpvGetPropertyString),
                free: sym!(b"mpv_free\0", FnMpvFree),
                wait_event: sym!(b"mpv_wait_event\0", FnMpvWaitEvent),
                error_string: sym!(b"mpv_error_string\0", FnMpvErrorString),
                render_context_create: sym!(
                    b"mpv_render_context_create\0",
                    FnMpvRenderContextCreate
                ),
                render_context_set_update_callback: sym!(
                    b"mpv_render_context_set_update_callback\0",
                    FnMpvRenderContextSetUpdateCallback
                ),
                render_context_update: sym!(
                    b"mpv_render_context_update\0",
                    FnMpvRenderContextUpdate
                ),
                render_context_render: sym!(
                    b"mpv_render_context_render\0",
                    FnMpvRenderContextRender
                ),
                render_context_report_swap: sym!(
                    b"mpv_render_context_report_swap\0",
                    FnMpvRenderContextReportSwap
                ),
                render_context_free: sym!(b"mpv_render_context_free\0", FnMpvRenderContextFree),
                stream_cb_add_ro: lib
                    .get::<FnMpvStreamCbAddRo>(b"mpv_stream_cb_add_ro\0")
                    .ok()
                    .map(|s| *s),
                _lib: lib,
            })
        }
    }

    fn err_str(&self, code: c_int) -> String {
        unsafe {
            let p = (self.error_string)(code);
            if p.is_null() {
                format!("error {}", code)
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }
}

// ============================================================================
// Windows WGL + opengl32.dll 函数地址解析器（供 libmpv OpenGL 渲染上下文使用）
// ============================================================================

#[cfg(windows)]
type FnWglGetProcAddress = unsafe extern "system" fn(*const c_char) -> *mut c_void;

#[cfg(windows)]
struct GlLoader {
    opengl32: Library,
    wgl_get_proc_address: FnWglGetProcAddress,
}

#[cfg(windows)]
impl GlLoader {
    fn new() -> Result<Self, String> {
        unsafe {
            let opengl32 =
                Library::new("opengl32.dll").map_err(|e| format!("无法加载 opengl32.dll: {}", e))?;
            let sym: libloading::Symbol<FnWglGetProcAddress> = opengl32
                .get(b"wglGetProcAddress\0")
                .map_err(|e| format!("无法解析 wglGetProcAddress: {}", e))?;
            let wgl_get_proc_address = *sym;
            Ok(Self {
                opengl32,
                wgl_get_proc_address,
            })
        }
    }
}

#[cfg(windows)]
unsafe extern "C" fn mpv_get_proc_address(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    if ctx.is_null() || name.is_null() {
        return ptr::null_mut();
    }
    let loader = &*(ctx as *const GlLoader);
    let p = (loader.wgl_get_proc_address)(name);
    let addr = p as usize;
    // Windows WGL 约定：0, 1, 2, 3, usize::MAX 均表示未找到，需回退查 opengl32.dll 导出表
    if addr != 0 && addr != 1 && addr != 2 && addr != 3 && addr != usize::MAX {
        return p;
    }
    if let Ok(cstr) = CStr::from_ptr(name).to_str() {
        let mut bytes = cstr.as_bytes().to_vec();
        bytes.push(0);
        if let Ok(sym) = loader.opengl32.get::<unsafe extern "C" fn()>(&bytes) {
            return (*sym) as *mut c_void;
        }
    }
    ptr::null_mut()
}

// ============================================================================
// 回调桥接（安全跨线程通知 egui 重绘）
// ============================================================================

struct RenderWakeup {
    dirty: AtomicBool,
    egui_ctx: egui::Context,
}

unsafe extern "C" fn on_mpv_render_update(cb_ctx: *mut c_void) {
    if cb_ctx.is_null() {
        return;
    }
    let wakeup = &*(cb_ctx as *const RenderWakeup);
    wakeup.dirty.store(true, Ordering::Release);
    wakeup.egui_ctx.request_repaint();
}

// ============================================================================
// libmpv 自定义零拷贝虚拟流回调（protocol = "fvrescue"）
// ============================================================================

unsafe extern "C" fn fv_stream_open_ro(
    user_data: *mut c_void,
    uri: *mut c_char,
    info: *mut MpvStreamCbInfo,
) -> c_int {
    let res = std::panic::catch_unwind(|| {
        if user_data.is_null() || uri.is_null() || info.is_null() {
            return MPV_ERROR_LOADING_FAILED;
        }
        let registry = &*(user_data as *const StreamRegistry);
        let uri_str = CStr::from_ptr(uri).to_string_lossy();
        let Some(spec) = registry.lookup(&uri_str) else {
            return MPV_ERROR_LOADING_FAILED;
        };
        let Ok(stream) = ActiveVirtualStream::open(spec) else {
            return MPV_ERROR_LOADING_FAILED;
        };
        let boxed = Box::new(stream);
        (*info).cookie = Box::into_raw(boxed) as *mut c_void;
        (*info).read_fn = Some(fv_stream_read);
        (*info).seek_fn = Some(fv_stream_seek);
        (*info).size_fn = Some(fv_stream_size);
        (*info).close_fn = Some(fv_stream_close);
        (*info).cancel_fn = Some(fv_stream_cancel);
        0
    });
    res.unwrap_or(MPV_ERROR_LOADING_FAILED)
}

unsafe extern "C" fn fv_stream_read(cookie: *mut c_void, buf: *mut c_char, nbytes: u64) -> i64 {
    let res = std::panic::catch_unwind(|| {
        if cookie.is_null() || buf.is_null() {
            return -1;
        }
        let stream = &mut *(cookie as *mut ActiveVirtualStream);
        let len = (nbytes as usize).min(4 * 1024 * 1024);
        let slice = std::slice::from_raw_parts_mut(buf as *mut u8, len);
        stream.read(slice)
    });
    res.unwrap_or(-1)
}

unsafe extern "C" fn fv_stream_seek(cookie: *mut c_void, offset: i64) -> i64 {
    let res = std::panic::catch_unwind(|| {
        if cookie.is_null() {
            return -1;
        }
        let stream = &mut *(cookie as *mut ActiveVirtualStream);
        stream.seek(offset)
    });
    res.unwrap_or(-1)
}

unsafe extern "C" fn fv_stream_size(cookie: *mut c_void) -> i64 {
    let res = std::panic::catch_unwind(|| {
        if cookie.is_null() {
            return -1;
        }
        let stream = &*(cookie as *const ActiveVirtualStream);
        stream.size() as i64
    });
    res.unwrap_or(-1)
}

unsafe extern "C" fn fv_stream_cancel(cookie: *mut c_void) {
    let _ = std::panic::catch_unwind(|| {
        if !cookie.is_null() {
            let stream = &*(cookie as *const ActiveVirtualStream);
            stream.cancel();
        }
    });
}

unsafe extern "C" fn fv_stream_close(cookie: *mut c_void) {
    let _ = std::panic::catch_unwind(|| {
        if !cookie.is_null() {
            drop(Box::from_raw(cookie as *mut ActiveVirtualStream));
        }
    });
}

// ============================================================================
// 视频后端（零拷贝 OpenGL FBO 主路径 + 软件渲染自动回退路径）
// ============================================================================

enum VideoRenderTarget {
    OpenGl {
        #[cfg(windows)]
        _gl_loader: Box<GlLoader>,
        fbo: glow::Framebuffer,
        /// 原始 GLuint（供 mpv_opengl_fbo 使用）
        fbo_raw_id: c_int,
        /// 已注册给 eframe 的原生纹理句柄（由 eframe 负责最终释放，禁止重复 delete）
        gl_tex: glow::Texture,
        egui_tex_id: TextureId,
        width: u32,
        height: u32,
    },
    Software {
        tex_handle: Option<TextureHandle>,
        rgba_buf: Vec<u8>,
        width: u32,
        height: u32,
    },
}

#[derive(Debug, Clone)]
pub struct TrackInfo {
    pub id: i64,
    pub label: String,
}

/// GPU 暗场去色块 / 去色带强度档位（实时作用于 libmpv 着色器，暂停时也可瞬时 A/B 对比）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebandMode {
    /// 关闭（100% 原始像素直出）
    Off,
    /// 轻度（默认开启：保留清晰细节与胶片质感，柔化轻微 8-bit 暗部断层）
    Light,
    /// 标准（适合主流流媒体 WEB-DL / 压制电影的明显暗场色块）
    Standard,
    /// 强力（针对低码率重度暗场宏块与严重色彩断层强力抹平）
    Strong,
}

impl DebandMode {
    pub fn next(self) -> Self {
        match self {
            DebandMode::Off => DebandMode::Light,
            DebandMode::Light => DebandMode::Standard,
            DebandMode::Standard => DebandMode::Strong,
            DebandMode::Strong => DebandMode::Off,
        }
    }

    pub fn is_on(self) -> bool {
        self != DebandMode::Off
    }

    pub fn label(self) -> &'static str {
        match self {
            DebandMode::Off => "关",
            DebandMode::Light => "轻度",
            DebandMode::Standard => "标准",
            DebandMode::Strong => "强力",
        }
    }

    pub fn short_btn_label(self) -> &'static str {
        match self {
            DebandMode::Off => "去色块",
            DebandMode::Light => "去色块:轻",
            DebandMode::Standard => "去色块:中",
            DebandMode::Strong => "去色块:强",
        }
    }

    /// 返回 (deband, iterations, threshold, range, grain) 对应 libmpv 属性值
    pub fn mpv_params(self) -> (&'static str, &'static str, &'static str, &'static str, &'static str) {
        match self {
            DebandMode::Off => ("no", "1", "32", "16", "0"),
            DebandMode::Light => ("yes", "1", "35", "16", "24"),
            DebandMode::Standard => ("yes", "2", "48", "18", "36"),
            DebandMode::Strong => ("yes", "4", "64", "22", "48"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VideoMeta {
    pub file_size: u64,
    pub file_format: String,
    pub video_format: String,
    pub video_codec: String,
    pub audio_codec: String,
    pub hwdec_current: String,
    pub render_backend: &'static str,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub audio_tracks: Vec<TrackInfo>,
    pub sub_tracks: Vec<TrackInfo>,
    pub current_aid: i64,
    pub current_sid: i64,
}

pub struct VideoEngine {
    api: MpvApi,
    handle: *mut MpvHandle,
    render_ctx: *mut MpvRenderContext,
    wakeup: Box<RenderWakeup>,
    stream_registry: Box<StreamRegistry>,
    stream_cb_ready: bool,
    target: VideoRenderTarget,

    pub path: PathBuf,
    pub siblings: Vec<PathBuf>,
    pub sibling_index: usize,

    pub paused: bool,
    pub time_pos: f64,
    pub duration: f64,
    pub percent_pos: f64,
    pub volume: f64,
    pub muted: bool,
    pub speed: f64,
    pub loop_file: bool,
    pub deband_mode: DebandMode,
    pub has_frame: bool,
    pub eof_reached: bool,
    pub meta: VideoMeta,
    pub play_mode: VideoPlayMode,
    pub probe_report: VideoProbeReport,
    pub is_partial_file: bool,
    pub needs_reference_mp4: bool,
    pub last_error: Option<String>,
    pub status_notice: Option<String>,

    fallback_stage: u8,
    pending_seek_after_load: Option<f64>,
}

impl VideoEngine {
    pub fn open(
        path: &Path,
        siblings: Vec<PathBuf>,
        sibling_index: usize,
        ctx: &egui::Context,
        frame: &mut eframe::Frame,
    ) -> Result<Self, String> {
        let api = MpvApi::load()?;
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            return Err("无法创建 libmpv 播放实例".to_string());
        }

        // 配置 libmpv 核心参数（硬件解码 + 16-bit 浮点高精度着色 + 防断层抖动 + 轻度暗场去色块）
        let default_deband = DebandMode::Light;
        let (db_on, db_iter, db_thr, db_rng, db_grn) = default_deband.mpv_params();
        let opts: &[(&str, &str)] = &[
            ("vo", "libmpv"),
            ("hwdec", "auto-copy"),
            ("keep-open", "yes"),
            ("osc", "no"),
            ("osd-level", "0"),
            ("input-default-bindings", "no"),
            ("input-vo-keyboard", "no"),
            ("sub-auto", "fuzzy"),
            ("audio-file-auto", "fuzzy"),
            ("video-timing-offset", "0"),
            ("volume-max", "150"),
            ("demuxer-max-bytes", "64MiB"),
            ("fbo-format", "rgba16f"),
            ("dither-depth", "auto"),
            ("dither", "fruit"),
            ("deband", db_on),
            ("deband-iterations", db_iter),
            ("deband-threshold", db_thr),
            ("deband-range", db_rng),
            ("deband-grain", db_grn),
        ];
        for &(k, v) in opts {
            set_option_str(&api, handle, k, v);
        }

        let init_rc = unsafe { (api.initialize)(handle) };
        if init_rc < 0 {
            let msg = api.err_str(init_rc);
            unsafe { (api.terminate_destroy)(handle) };
            return Err(format!("libmpv 初始化失败: {}", msg));
        }

        // 注册零拷贝自定义虚拟流协议 `fvrescue://`（用于跳过前导空洞与无 moov MP4 实时抢救）
        let mut stream_registry = Box::new(StreamRegistry::new());
        let stream_cb_ready = if let Some(add_ro) = api.stream_cb_add_ro {
            let proto = CString::new("fvrescue").unwrap();
            let rc = unsafe {
                add_ro(
                    handle,
                    proto.as_ptr(),
                    (&mut *stream_registry as *mut StreamRegistry) as *mut c_void,
                    fv_stream_open_ro,
                )
            };
            rc >= 0
        } else {
            false
        };

        // 优先尝试零拷贝 OpenGL GPU FBO 渲染，不支持时自动无缝回退到软件渲染
        let (render_ctx, target, backend_label) = match Self::init_opengl_target(&api, handle, frame)
        {
            Ok((rc, t)) => (rc, t, "OpenGL GPU 零拷贝 FBO"),
            Err(_) => {
                let (rc, t) = Self::init_software_target(&api, handle)?;
                (rc, t, "CPU 软件渲染回退")
            }
        };

        let mut wakeup = Box::new(RenderWakeup {
            dirty: AtomicBool::new(true),
            egui_ctx: ctx.clone(),
        });
        unsafe {
            (api.render_context_set_update_callback)(
                render_ctx,
                Some(on_mpv_render_update),
                (&mut *wakeup as *mut RenderWakeup) as *mut c_void,
            );
        }

        let file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let mut engine = Self {
            api,
            handle,
            render_ctx,
            wakeup,
            stream_registry,
            stream_cb_ready,
            target,
            path: path.to_path_buf(),
            siblings,
            sibling_index,
            paused: false,
            time_pos: 0.0,
            duration: 0.0,
            percent_pos: 0.0,
            volume: 100.0,
            muted: false,
            speed: 1.0,
            loop_file: false,
            deband_mode: default_deband,
            has_frame: false,
            eof_reached: false,
            meta: VideoMeta {
                file_size,
                render_backend: backend_label,
                ..VideoMeta::default()
            },
            play_mode: VideoPlayMode::Normal,
            probe_report: VideoProbeReport::default(),
            is_partial_file: false,
            needs_reference_mp4: false,
            last_error: None,
            status_notice: None,
            fallback_stage: 0,
            pending_seek_after_load: None,
        };

        engine.load_file(path);
        Ok(engine)
    }

    fn init_opengl_target(
        api: &MpvApi,
        handle: *mut MpvHandle,
        frame: &mut eframe::Frame,
    ) -> Result<(*mut MpvRenderContext, VideoRenderTarget), String> {
        #[cfg(not(windows))]
        {
            let _ = (api, handle, frame);
            return Err("OpenGL WGL loader only enabled on Windows".to_string());
        }

        #[cfg(windows)]
        {
            let gl = frame
                .gl()
                .ok_or_else(|| "eframe 未提供 OpenGL 上下文".to_string())?
                .clone();
            let mut gl_loader = Box::new(GlLoader::new()?);

            let api_type = CString::new("opengl").unwrap();
            let renderer_gpu = CString::new("gpu").unwrap();
            let mut gl_init = MpvOpenGlInitParams {
                get_proc_address: mpv_get_proc_address,
                get_proc_address_ctx: (&mut *gl_loader as *mut GlLoader) as *mut c_void,
            };

            let mut params = [
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_API_TYPE,
                    data: api_type.as_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                    data: (&mut gl_init as *mut MpvOpenGlInitParams) as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_RENDERER,
                    data: renderer_gpu.as_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_INVALID,
                    data: ptr::null_mut(),
                },
            ];

            let mut render_ctx: *mut MpvRenderContext = ptr::null_mut();
            let rc = unsafe { (api.render_context_create)(&mut render_ctx, handle, params.as_mut_ptr()) };
            if rc < 0 || render_ctx.is_null() {
                return Err(format!("OpenGL 渲染器创建失败: {}", api.err_str(rc)));
            }

            // 创建初始 1280x720 离屏 RGBA8 FBO 与纹理（后续随视频分辨率原地调整，零 ID 泄漏）
            let init_w = 1280u32;
            let init_h = 720u32;
            let (fbo, gl_tex) = unsafe { create_gl_fbo_and_tex(&gl, init_w, init_h)? };
            let fbo_raw_id = fbo.0.get() as c_int;
            let egui_tex_id = frame.register_native_glow_texture(gl_tex);

            Ok((
                render_ctx,
                VideoRenderTarget::OpenGl {
                    _gl_loader: gl_loader,
                    fbo,
                    fbo_raw_id,
                    gl_tex,
                    egui_tex_id,
                    width: init_w,
                    height: init_h,
                },
            ))
        }
    }

    fn init_software_target(
        api: &MpvApi,
        handle: *mut MpvHandle,
    ) -> Result<(*mut MpvRenderContext, VideoRenderTarget), String> {
        let api_type = CString::new("sw").unwrap();
        let mut params = [
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_API_TYPE,
                data: api_type.as_ptr() as *mut c_void,
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_INVALID,
                data: ptr::null_mut(),
            },
        ];
        let mut render_ctx: *mut MpvRenderContext = ptr::null_mut();
        let rc = unsafe { (api.render_context_create)(&mut render_ctx, handle, params.as_mut_ptr()) };
        if rc < 0 || render_ctx.is_null() {
            return Err(format!("libmpv 软件渲染器创建失败: {}", api.err_str(rc)));
        }

        Ok((
            render_ctx,
            VideoRenderTarget::Software {
                tex_handle: None,
                rgba_buf: Vec::new(),
                width: 0,
                height: 0,
            },
        ))
    }

    /// 在已有 libmpv 实例上秒切新视频文件（正常文件零开销直通；未完成/残缺文件自动启用容错或抢救管线）
    pub fn load_file(&mut self, path: &Path) {
        self.load_file_internal(path, None);
    }

    /// 重新加载正在下载增长中的视频，并自动跳回刷新前的播放进度
    pub fn reload_growing_file(&mut self) {
        let p = self.path.clone();
        let prev_pos = if self.time_pos > 0.3 {
            Some(self.time_pos)
        } else {
            None
        };
        self.load_file_internal(&p, prev_pos);
    }

    /// 使用用户手动指定的完整同源 MP4/MOV 作为参考，零拷贝重建虚拟索引并立即预览
    pub fn rescue_with_reference_mp4(&mut self, ref_path: &Path) -> Result<String, String> {
        if !self.stream_cb_ready {
            return Err("当前 libmpv 版本不支持自定义虚拟流回调 (mpv_stream_cb_add_ro)".to_string());
        }
        let plan = video_rescue::build_ref_mp4_rescue(&self.path, &self.probe_report, ref_path)?;
        let summary = plan.mode.summary();
        self.start_rescue_plan(plan);
        Ok(summary)
    }

    /// 手动切换至软解容错模式重载当前视频（遇到花屏/损坏块/硬解异常时可用）
    pub fn force_tolerance_reload(&mut self) {
        let prev_pos = if self.time_pos > 0.3 {
            Some(self.time_pos)
        } else {
            None
        };
        self.pending_seek_after_load = prev_pos;
        self.start_tolerance_load("手动启用软解容错与索引重建".to_string());
    }

    pub fn take_status_notice(&mut self) -> Option<String> {
        self.status_notice.take()
    }

    fn load_file_internal(&mut self, path: &Path, restore_pos: Option<f64>) {
        self.path = path.to_path_buf();
        self.has_frame = false;
        self.eof_reached = false;
        self.time_pos = 0.0;
        self.duration = 0.0;
        self.percent_pos = 0.0;
        self.last_error = None;
        self.needs_reference_mp4 = false;
        self.status_notice = None;
        self.pending_seek_after_load = restore_pos;
        self.meta.file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        self.meta.width = 0;
        self.meta.height = 0;
        self.meta.audio_tracks.clear();
        self.meta.sub_tracks.clear();

        // 快速预检文件是否带有下载临时后缀、前导全零空洞或缺少 MP4 moov
        let report = video_rescue::probe_video_file(path);
        self.is_partial_file = report.looks_incomplete();
        self.probe_report = report.clone();

        // 策略 1：明确检测到前导大空洞或 MP4 缺少/截断 moov 时，直接优先走零拷贝抢救流
        if self.stream_cb_ready
            && (report.leading_zero_bytes >= 4096 || report.is_mp4_missing_moov())
        {
            match video_rescue::build_auto_rescue_plan(path, &report, None) {
                Ok(plan) => {
                    self.start_rescue_plan(plan);
                    return;
                }
                Err(_) => {
                    // 即使自动抢救暂未匹配参考视频，先走一次容错模式尝试（兼容特殊 fMP4 / 变体容器）
                }
            }
        }

        // 策略 2：明确是下载中的未完成文件（.!qb / .part / .crdownload / .xltd 等）直接启用容错模式
        if report.looks_incomplete() {
            let reason = if report.has_download_suffix {
                "检测到未完成下载临时文件，已启用软解与索引重建".to_string()
            } else if report.is_mp4_missing_moov() {
                "检测到 MP4 索引不完整，尝试强兼容解码".to_string()
            } else {
                "检测到残缺/增长流，已启用容错解码".to_string()
            };
            self.start_tolerance_load(reason);
            return;
        }

        // 策略 3：常规完整视频——保持最高效的标准硬解直通，0 额外开销
        self.fallback_stage = 0;
        self.play_mode = VideoPlayMode::Normal;
        self.apply_normal_options();
        let path_str = path.to_string_lossy();
        self.run_command(&["loadfile", &path_str, "replace"]);
        self.set_paused(false);
        self.wakeup.dirty.store(true, Ordering::Release);
    }

    pub fn set_deband_mode(&mut self, mode: DebandMode) {
        self.deband_mode = mode;
        let (db_on, db_iter, db_thr, db_rng, db_grn) = mode.mpv_params();
        self.set_string("deband", db_on);
        if mode.is_on() {
            self.set_string("deband-iterations", db_iter);
            self.set_string("deband-threshold", db_thr);
            self.set_string("deband-range", db_rng);
            self.set_string("deband-grain", db_grn);
        }
        // 即使当前视频处于暂停状态也立即触发 GPU 重渲当前帧，便于实时 A/B 对比效果
        self.wakeup.dirty.store(true, Ordering::Release);
    }

    pub fn cycle_deband_mode(&mut self) -> String {
        let next = self.deband_mode.next();
        self.set_deband_mode(next);
        match next {
            DebandMode::Off => "暗场去色块 (Deband): 关闭（原画直出）".to_string(),
            DebandMode::Light => "暗场去色块 (Deband): 轻度（保细节柔化断层）".to_string(),
            DebandMode::Standard => "暗场去色块 (Deband): 标准（流媒体暗场优化）".to_string(),
            DebandMode::Strong => "暗场去色块 (Deband): 强力（重度低码率暗块修复）".to_string(),
        }
    }

    fn apply_normal_options(&self) {
        self.set_string("hwdec", "auto-copy");
        self.set_string("index", "default");
        self.set_string("force-seekable", "no");
        self.set_string("demuxer-lavf-format", "");
        self.set_string("demuxer-lavf-o", "");
        self.set_string("vd-lavc-o", "");
    }

    fn apply_tolerance_options(&self, lavf_format: Option<&str>) {
        // 残缺/含空洞视频切纯软解 + 自动重建缺失索引 + 忽略 FFmpeg 坏包错误
        self.set_string("hwdec", "no");
        self.set_string("index", "recreate");
        self.set_string("force-seekable", "yes");
        self.set_string("demuxer-lavf-format", lavf_format.unwrap_or(""));
        self.set_string(
            "demuxer-lavf-o",
            "fflags=+genpts+igndts+discardcorrupt,err_detect=ignore_err",
        );
        self.set_string("vd-lavc-o", "err_detect=ignore_err");
    }

    fn start_tolerance_load(&mut self, reason: String) {
        self.fallback_stage = 1;
        self.play_mode = VideoPlayMode::Tolerance { reason };
        self.is_partial_file = true;
        self.last_error = None;
        self.apply_tolerance_options(None);
        let path_str = self.path.to_string_lossy().into_owned();
        self.run_command(&["loadfile", &path_str, "replace"]);
        self.set_paused(false);
        self.wakeup.dirty.store(true, Ordering::Release);
    }

    fn start_rescue_plan(&mut self, plan: RescuePlan) {
        self.fallback_stage = 2;
        self.is_partial_file = true;
        self.needs_reference_mp4 = false;
        self.last_error = None;
        self.has_frame = false;
        self.eof_reached = false;
        self.status_notice = Some(plan.mode.summary());
        self.play_mode = plan.mode;
        self.apply_tolerance_options(plan.lavf_format);

        let uri = self.stream_registry.register(plan.spec);
        self.run_command(&["loadfile", &uri, "replace"]);
        self.set_paused(false);
        self.wakeup.dirty.store(true, Ordering::Release);
    }

    fn handle_playback_error(&mut self, err_code: c_int) {
        // 阶段 0 -> 1：普通模式失败时，自动无缝降级到“容错软解 + 索引重建”重试
        if self.fallback_stage == 0 {
            self.start_tolerance_load("常规解码失败，已自动切换软解容错模式".to_string());
            return;
        }

        // 阶段 1 -> 2：容错模式依然失败，尝试零拷贝虚拟流抢救（跳过空洞 / MP4 同目录参考或盲扫）
        if self.fallback_stage == 1 && self.stream_cb_ready {
            self.fallback_stage = 2;
            match video_rescue::build_auto_rescue_plan(&self.path, &self.probe_report, None) {
                Ok(plan) => {
                    self.start_rescue_plan(plan);
                    return;
                }
                Err(rescue_msg) => {
                    if self.probe_report.is_mp4_missing_moov() {
                        self.needs_reference_mp4 = true;
                        self.last_error = Some(rescue_msg);
                        return;
                    }
                }
            }
        }

        if self.probe_report.is_mp4_missing_moov() || self.probe_report.is_mp4_family(&self.path) {
            self.needs_reference_mp4 = true;
            self.last_error = Some(
                "该 MP4 缺少末尾索引 (moov) 或文件头不完整，无法直接读取画面参数。\n可点击下方按钮选择一个同设备/同系列的完整 MP4 作为参考，实时重建索引预览（不修改原文件）。"
                    .to_string(),
            );
        } else if self.probe_report.leading_zero_bytes >= self.probe_report.file_size
            && self.probe_report.file_size > 0
        {
            self.last_error = Some(
                "文件内容目前全部为空（全零预分配占位，尚未下载到有效视频数据块）。".to_string(),
            );
        } else {
            self.last_error = Some(format!(
                "视频解码或播放出错: {}\n（若为未下完文件，可能已被下载器加密，或首尾关键数据块尚未下载完成）",
                self.api.err_str(err_code)
            ));
        }
    }

    /// 每帧非阻塞轮询 libmpv 事件、同步播放进度并在有新帧时渲染到 GPU 纹理
    pub fn poll_and_render(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        // 1. 非阻塞排空全部待处理事件
        let mut need_meta_refresh = false;
        let mut deferred_error: Option<c_int> = None;
        loop {
            let ev = unsafe { (self.api.wait_event)(self.handle, 0.0) };
            if ev.is_null() {
                break;
            }
            let event_id = unsafe { (*ev).event_id };
            if event_id == MPV_EVENT_NONE {
                break;
            }
            match event_id {
                MPV_EVENT_FILE_LOADED => {
                    need_meta_refresh = true;
                    self.last_error = None;
                    if let Some(target_pos) = self.pending_seek_after_load.take() {
                        if target_pos > 0.2 {
                            let arg = format!("{:.3}", target_pos);
                            self.run_command(&["seek", &arg, "absolute"]);
                        }
                    }
                    self.wakeup.dirty.store(true, Ordering::Release);
                }
                MPV_EVENT_VIDEO_RECONFIG | MPV_EVENT_AUDIO_RECONFIG => {
                    need_meta_refresh = true;
                    self.wakeup.dirty.store(true, Ordering::Release);
                }
                MPV_EVENT_PLAYBACK_RESTART => {
                    self.eof_reached = false;
                    self.wakeup.dirty.store(true, Ordering::Release);
                }
                MPV_EVENT_END_FILE => unsafe {
                    if !(*ev).data.is_null() {
                        let ef = &*((*ev).data as *const MpvEventEndFile);
                        if ef.reason == MPV_END_FILE_REASON_ERROR {
                            deferred_error = Some(ef.error);
                        }
                    }
                },
                _ => {}
            }
        }

        if let Some(err_code) = deferred_error {
            self.handle_playback_error(err_code);
        }

        if need_meta_refresh {
            self.refresh_metadata();
        }

        // 2. 轻量读取播放状态与进度
        if let Some(t) = self.get_double("time-pos") {
            self.time_pos = t.max(0.0);
        }
        if let Some(d) = self.get_double("duration") {
            if d > 0.0 {
                self.duration = d;
            }
        }
        if let Some(pct) = self.get_double("percent-pos") {
            if pct.is_finite() {
                self.percent_pos = pct.clamp(0.0, 100.0);
            }
        }
        if let Some(p) = self.get_flag("pause") {
            self.paused = p;
        }
        if let Some(eof) = self.get_flag("eof-reached") {
            self.eof_reached = eof;
        }
        if self.meta.width == 0 {
            if let (Some(w), Some(h)) = (self.get_int64("dwidth"), self.get_int64("dheight")) {
                if w > 0 && h > 0 {
                    self.meta.width = w as u32;
                    self.meta.height = h as u32;
                    self.refresh_metadata();
                }
            }
        }

        // 3. 仅在有新帧通知时执行渲染（暂停时 0% 渲染开销）
        let was_dirty = self.wakeup.dirty.swap(false, Ordering::AcqRel);
        if was_dirty {
            let flags = unsafe { (self.api.render_context_update)(self.render_ctx) };
            if (flags & MPV_RENDER_UPDATE_FRAME) != 0 || !self.has_frame {
                self.render_current_frame(ctx, frame);
            }
        }

        // 播放期间按低频保底刷新时间码（即使纯音频或低帧率视频也让进度条丝滑推进）
        if !self.paused && !self.eof_reached {
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        }
    }

    fn render_current_frame(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let target_w = self.meta.width.clamp(320, 3840);
        let target_h = self.meta.height.clamp(240, 2160);

        match &mut self.target {
            VideoRenderTarget::OpenGl {
                fbo,
                fbo_raw_id,
                gl_tex,
                width,
                height,
                ..
            } => {
                let Some(gl) = frame.gl() else {
                    return;
                };
                // 若视频实际显示分辨率改变，原地更新同一 GL 纹理尺寸（零句柄泄漏）
                if self.meta.width > 0 && (*width != target_w || *height != target_h) {
                    unsafe {
                        resize_gl_tex_on_fbo(gl, *fbo, *gl_tex, target_w, target_h);
                    }
                    *width = target_w;
                    *height = target_h;
                }

                let mut fbo_desc = MpvOpenGlFbo {
                    fbo: *fbo_raw_id,
                    w: *width as c_int,
                    h: *height as c_int,
                    internal_format: glow::RGBA8 as c_int,
                };
                // mpv 默认 FLIP_Y=0 将视频顶部绘入 FBO 第 0 行，恰好匹配 egui uv.y=0 在顶部的采样约定
                let mut flip_y: c_int = 0;
                let mut block: c_int = 0;
                let mut params = [
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_OPENGL_FBO,
                        data: (&mut fbo_desc as *mut MpvOpenGlFbo) as *mut c_void,
                    },
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_FLIP_Y,
                        data: (&mut flip_y as *mut c_int) as *mut c_void,
                    },
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                        data: (&mut block as *mut c_int) as *mut c_void,
                    },
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_INVALID,
                        data: ptr::null_mut(),
                    },
                ];
                let rc = unsafe { (self.api.render_context_render)(self.render_ctx, params.as_mut_ptr()) };
                // 务必恢复默认帧缓冲 0，避免干扰 egui_glow 主渲染管线
                unsafe {
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    (self.api.render_context_report_swap)(self.render_ctx);
                }
                if rc >= 0 && self.meta.width > 0 {
                    self.has_frame = true;
                }
            }
            VideoRenderTarget::Software {
                tex_handle,
                rgba_buf,
                width,
                height,
            } => {
                if self.meta.width == 0 || self.meta.height == 0 {
                    return;
                }
                // 软件回退限制最大边 1920 以保证流畅实时播放
                let scale = (1920.0 / (self.meta.width.max(self.meta.height) as f32)).min(1.0);
                let sw_w = ((self.meta.width as f32 * scale).round() as u32).max(16) & !3;
                let sw_h = ((self.meta.height as f32 * scale).round() as u32).max(16);
                let stride = (sw_w as usize) * 4;
                let needed = stride * (sw_h as usize);
                if rgba_buf.len() != needed {
                    rgba_buf.resize(needed, 255);
                }
                let mut size = [sw_w as c_int, sw_h as c_int];
                let fmt = CString::new("rgb0").unwrap();
                let mut stride_val = stride;
                let mut block: c_int = 0;
                let mut params = [
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_SW_SIZE,
                        data: size.as_mut_ptr() as *mut c_void,
                    },
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_SW_FORMAT,
                        data: fmt.as_ptr() as *mut c_void,
                    },
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_SW_STRIDE,
                        data: (&mut stride_val as *mut usize) as *mut c_void,
                    },
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_SW_POINTER,
                        data: rgba_buf.as_mut_ptr() as *mut c_void,
                    },
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                        data: (&mut block as *mut c_int) as *mut c_void,
                    },
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_INVALID,
                        data: ptr::null_mut(),
                    },
                ];
                let rc = unsafe { (self.api.render_context_render)(self.render_ctx, params.as_mut_ptr()) };
                if rc >= 0 {
                    // rgb0 的第 4 字节未定义，统一置为不透明 255
                    for px in rgba_buf.chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                    let ci =
                        ColorImage::from_rgba_unmultiplied([sw_w as usize, sw_h as usize], rgba_buf);
                    let opts = TextureOptions {
                        magnification: TextureFilter::Linear,
                        minification: TextureFilter::Linear,
                        wrap_mode: egui::TextureWrapMode::ClampToEdge,
                        mipmap_mode: None,
                    };
                    if let Some(th) = tex_handle {
                        th.set(ci, opts);
                    } else {
                        *tex_handle = Some(ctx.load_texture("fv_video_sw", ci, opts));
                    }
                    *width = sw_w;
                    *height = sw_h;
                    self.has_frame = true;
                }
            }
        }
    }

    /// 返回可用于 egui 渲染的视频纹理 ID 与逻辑显示尺寸
    pub fn texture_and_size(&self) -> Option<(TextureId, [f32; 2])> {
        if !self.has_frame {
            return None;
        }
        match &self.target {
            VideoRenderTarget::OpenGl {
                egui_tex_id,
                width,
                height,
                ..
            } => Some((*egui_tex_id, [*width as f32, *height as f32])),
            VideoRenderTarget::Software {
                tex_handle,
                width,
                height,
                ..
            } => tex_handle
                .as_ref()
                .map(|t| (t.id(), [*width as f32, *height as f32])),
        }
    }

    /// 提取当前视频帧 RGBA 像素（用于 Ctrl+C 一键高清截帧到系统剪贴板）
    pub fn capture_current_frame_rgba(
        &self,
        frame: &eframe::Frame,
    ) -> Result<(u32, u32, Vec<u8>), String> {
        if !self.has_frame {
            return Err("当前尚未解码出视频画面".to_string());
        }
        match &self.target {
            VideoRenderTarget::OpenGl {
                fbo, width, height, ..
            } => {
                let gl = frame.gl().ok_or_else(|| "OpenGL 上下文不可用".to_string())?;
                let w = *width;
                let h = *height;
                let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
                unsafe {
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(*fbo));
                    gl.read_pixels(
                        0,
                        0,
                        w as i32,
                        h as i32,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(&mut buf)),
                    );
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                }
                // FBO 以 FLIP_Y=0 渲染，row 0 即为视觉顶部，直接保证 alpha=255 即可
                for px in buf.chunks_exact_mut(4) {
                    px[3] = 255;
                }
                Ok((w, h, buf))
            }
            VideoRenderTarget::Software {
                rgba_buf,
                width,
                height,
                ..
            } => Ok((*width, *height, rgba_buf.clone())),
        }
    }

    /// 在 OpenGL 上下文仍然有效时安全释放全部 libmpv 与 FBO 资源
    pub fn shutdown(&mut self, gl: Option<&glow::Context>) {
        if !self.render_ctx.is_null() {
            unsafe {
                (self.api.render_context_set_update_callback)(
                    self.render_ctx,
                    None,
                    ptr::null_mut(),
                );
                (self.api.render_context_free)(self.render_ctx);
            }
            self.render_ctx = ptr::null_mut();
        }
        if let VideoRenderTarget::OpenGl { fbo, .. } = &self.target {
            if let Some(gl) = gl {
                unsafe {
                    gl.delete_framebuffer(*fbo);
                }
            }
        }
        if !self.handle.is_null() {
            unsafe {
                (self.api.terminate_destroy)(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }

    // ── 播放控制 API ──────────────────────────────────────────────────────────

    pub fn toggle_pause(&mut self) {
        if self.eof_reached {
            self.seek_absolute(0.0);
            self.set_paused(false);
        } else {
            self.set_paused(!self.paused);
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        self.set_flag("pause", paused);
    }

    pub fn seek_relative(&mut self, delta_secs: f64) {
        let arg = format!("{:.3}", delta_secs);
        self.run_command(&["seek", &arg, "relative"]);
    }

    pub fn seek_absolute(&mut self, pos_secs: f64) {
        let clamped = pos_secs.clamp(0.0, self.duration.max(0.0));
        self.time_pos = clamped;
        let arg = format!("{:.3}", clamped);
        self.run_command(&["seek", &arg, "absolute"]);
    }

    /// 按百分比跳转（适用于缺少总时长元数据的未完成 TS / MKV / 裸流）
    pub fn seek_percent(&mut self, pct: f64) {
        let clamped = pct.clamp(0.0, 100.0);
        self.percent_pos = clamped;
        let arg = format!("{:.2}", clamped);
        self.run_command(&["seek", &arg, "absolute-percent"]);
    }

    pub fn frame_step(&mut self, forward: bool) {
        self.paused = true;
        if forward {
            self.run_command(&["frame-step"]);
        } else {
            self.run_command(&["frame-back-step"]);
        }
    }

    pub fn set_volume(&mut self, vol: f64) {
        let v = vol.clamp(0.0, 150.0);
        self.volume = v;
        if v > 0.0 && self.muted {
            self.set_muted(false);
        }
        self.set_double("volume", v);
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.set_flag("mute", muted);
    }

    pub fn set_speed(&mut self, speed: f64) {
        let s = (speed * 100.0).round() / 100.0;
        let clamped = s.clamp(0.25, 4.0);
        self.speed = clamped;
        self.set_double("speed", clamped);
    }

    pub fn toggle_loop(&mut self) {
        self.loop_file = !self.loop_file;
        let val = if self.loop_file { "inf" } else { "no" };
        self.set_string("loop-file", val);
    }

    pub fn cycle_sub_track(&mut self) -> String {
        if self.meta.sub_tracks.is_empty() {
            return "当前视频无内嵌或同名字幕".to_string();
        }
        let next = if self.meta.current_sid <= 0 {
            self.meta.sub_tracks[0].id
        } else if let Some(pos) = self
            .meta
            .sub_tracks
            .iter()
            .position(|t| t.id == self.meta.current_sid)
        {
            if pos + 1 < self.meta.sub_tracks.len() {
                self.meta.sub_tracks[pos + 1].id
            } else {
                0
            }
        } else {
            self.meta.sub_tracks[0].id
        };
        self.meta.current_sid = next;
        if next <= 0 {
            self.set_string("sid", "no");
            "字幕: 已关闭".to_string()
        } else {
            let id_str = next.to_string();
            self.set_string("sid", &id_str);
            let lbl = self
                .meta
                .sub_tracks
                .iter()
                .find(|t| t.id == next)
                .map(|t| t.label.as_str())
                .unwrap_or("字幕");
            format!("字幕: {}", lbl)
        }
    }

    pub fn cycle_audio_track(&mut self) -> String {
        if self.meta.audio_tracks.len() <= 1 {
            return "当前视频仅 1 条音轨".to_string();
        }
        let cur_pos = self
            .meta
            .audio_tracks
            .iter()
            .position(|t| t.id == self.meta.current_aid)
            .unwrap_or(0);
        let next = &self.meta.audio_tracks[(cur_pos + 1) % self.meta.audio_tracks.len()];
        self.meta.current_aid = next.id;
        let id_str = next.id.to_string();
        self.set_string("aid", &id_str);
        format!("音轨: {}", next.label)
    }

    fn refresh_metadata(&mut self) {
        if let (Some(w), Some(h)) = (self.get_int64("dwidth"), self.get_int64("dheight")) {
            if w > 0 && h > 0 {
                self.meta.width = w as u32;
                self.meta.height = h as u32;
            }
        }
        self.meta.file_format = self.get_string("file-format").unwrap_or_default();
        self.meta.video_format = self
            .get_string("video-format")
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_default();
        self.meta.video_codec = self.get_string("video-codec").unwrap_or_default();
        self.meta.audio_codec = self.get_string("audio-codec").unwrap_or_default();
        self.meta.hwdec_current = self
            .get_string("hwdec-current")
            .filter(|s| !s.is_empty() && s != "no")
            .unwrap_or_else(|| "软件解码".to_string());
        self.meta.fps = self
            .get_double("container-fps")
            .or_else(|| self.get_double("estimated-vf-fps"))
            .unwrap_or(0.0);
        self.meta.current_aid = self.get_int64("aid").unwrap_or(0);
        self.meta.current_sid = self.get_int64("sid").unwrap_or(0);

        // 读取全部音轨与字幕轨列表
        self.meta.audio_tracks.clear();
        self.meta.sub_tracks.clear();
        let count = self.get_int64("track-list/count").unwrap_or(0).clamp(0, 64);
        for i in 0..count {
            let kind = self
                .get_string(&format!("track-list/{}/type", i))
                .unwrap_or_default();
            let id = self
                .get_int64(&format!("track-list/{}/id", i))
                .unwrap_or(i + 1);
            let lang = self
                .get_string(&format!("track-list/{}/lang", i))
                .unwrap_or_default();
            let title = self
                .get_string(&format!("track-list/{}/title", i))
                .unwrap_or_default();
            let codec = self
                .get_string(&format!("track-list/{}/codec", i))
                .unwrap_or_default();
            let mut parts = Vec::new();
            if !title.is_empty() {
                parts.push(title);
            }
            if !lang.is_empty() {
                parts.push(lang);
            }
            if !codec.is_empty() {
                parts.push(codec);
            }
            let label = if parts.is_empty() {
                format!("#{}", id)
            } else {
                format!("#{} {}", id, parts.join(" · "))
            };
            if kind == "audio" {
                self.meta.audio_tracks.push(TrackInfo { id, label });
            } else if kind == "sub" {
                self.meta.sub_tracks.push(TrackInfo { id, label });
            }
        }
    }

    // ── 低级 C FFI 辅助封装 ───────────────────────────────────────────────────

    fn run_command(&self, args: &[&str]) {
        if self.handle.is_null() {
            return;
        }
        let cstrings: Vec<CString> = args
            .iter()
            .filter_map(|s| CString::new(*s).ok())
            .collect();
        let mut ptrs: Vec<*const c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(ptr::null());
        unsafe {
            (self.api.command)(self.handle, ptrs.as_ptr());
        }
    }

    fn set_flag(&self, name: &str, val: bool) {
        if self.handle.is_null() {
            return;
        }
        if let Ok(cn) = CString::new(name) {
            let mut v: c_int = if val { 1 } else { 0 };
            unsafe {
                (self.api.set_property)(
                    self.handle,
                    cn.as_ptr(),
                    MPV_FORMAT_FLAG,
                    (&mut v as *mut c_int) as *mut c_void,
                );
            }
        }
    }

    fn set_double(&self, name: &str, val: f64) {
        if self.handle.is_null() {
            return;
        }
        if let Ok(cn) = CString::new(name) {
            let mut v = val;
            unsafe {
                (self.api.set_property)(
                    self.handle,
                    cn.as_ptr(),
                    MPV_FORMAT_DOUBLE,
                    (&mut v as *mut f64) as *mut c_void,
                );
            }
        }
    }

    fn set_string(&self, name: &str, val: &str) {
        if self.handle.is_null() {
            return;
        }
        if let (Ok(cn), Ok(cv)) = (CString::new(name), CString::new(val)) {
            unsafe {
                (self.api.set_property_string)(self.handle, cn.as_ptr(), cv.as_ptr());
            }
        }
    }

    fn get_flag(&self, name: &str) -> Option<bool> {
        if self.handle.is_null() {
            return None;
        }
        let cn = CString::new(name).ok()?;
        let mut v: c_int = 0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                cn.as_ptr(),
                MPV_FORMAT_FLAG,
                (&mut v as *mut c_int) as *mut c_void,
            )
        };
        if rc >= 0 {
            Some(v != 0)
        } else {
            None
        }
    }

    fn get_int64(&self, name: &str) -> Option<i64> {
        if self.handle.is_null() {
            return None;
        }
        let cn = CString::new(name).ok()?;
        let mut v: i64 = 0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                cn.as_ptr(),
                MPV_FORMAT_INT64,
                (&mut v as *mut i64) as *mut c_void,
            )
        };
        if rc >= 0 {
            Some(v)
        } else {
            None
        }
    }

    fn get_double(&self, name: &str) -> Option<f64> {
        if self.handle.is_null() {
            return None;
        }
        let cn = CString::new(name).ok()?;
        let mut v: f64 = 0.0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                cn.as_ptr(),
                MPV_FORMAT_DOUBLE,
                (&mut v as *mut f64) as *mut c_void,
            )
        };
        if rc >= 0 {
            Some(v)
        } else {
            None
        }
    }

    fn get_string(&self, name: &str) -> Option<String> {
        if self.handle.is_null() {
            return None;
        }
        let cn = CString::new(name).ok()?;
        unsafe {
            let p = (self.api.get_property_string)(self.handle, cn.as_ptr());
            if p.is_null() {
                return None;
            }
            let s = CStr::from_ptr(p).to_string_lossy().into_owned();
            (self.api.free)(p as *mut c_void);
            Some(s)
        }
    }
}

impl Drop for VideoEngine {
    fn drop(&mut self) {
        self.shutdown(None);
    }
}

fn set_option_str(api: &MpvApi, handle: *mut MpvHandle, key: &str, val: &str) {
    if let (Ok(ck), Ok(cv)) = (CString::new(key), CString::new(val)) {
        unsafe {
            (api.set_option_string)(handle, ck.as_ptr(), cv.as_ptr());
        }
    }
}

unsafe fn create_gl_fbo_and_tex(
    gl: &glow::Context,
    w: u32,
    h: u32,
) -> Result<(glow::Framebuffer, glow::Texture), String> {
    let tex = gl
        .create_texture()
        .map_err(|e| format!("无法创建 OpenGL 纹理: {}", e))?;
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_WRAP_S,
        glow::CLAMP_TO_EDGE as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_WRAP_T,
        glow::CLAMP_TO_EDGE as i32,
    );
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::RGBA8 as i32,
        w as i32,
        h as i32,
        0,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        glow::PixelUnpackData::Slice(None),
    );
    gl.bind_texture(glow::TEXTURE_2D, None);

    let fbo = gl
        .create_framebuffer()
        .map_err(|e| format!("无法创建 OpenGL FBO: {}", e))?;
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
    gl.framebuffer_texture_2d(
        glow::FRAMEBUFFER,
        glow::COLOR_ATTACHMENT0,
        glow::TEXTURE_2D,
        Some(tex),
        0,
    );
    let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    if status != glow::FRAMEBUFFER_COMPLETE {
        gl.delete_framebuffer(fbo);
        gl.delete_texture(tex);
        return Err(format!("OpenGL FBO 不完整 (status=0x{:X})", status));
    }

    Ok((fbo, tex))
}

unsafe fn resize_gl_tex_on_fbo(
    gl: &glow::Context,
    fbo: glow::Framebuffer,
    tex: glow::Texture,
    w: u32,
    h: u32,
) {
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::RGBA8 as i32,
        w as i32,
        h as i32,
        0,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        glow::PixelUnpackData::Slice(None),
    );
    gl.bind_texture(glow::TEXTURE_2D, None);
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
    gl.framebuffer_texture_2d(
        glow::FRAMEBUFFER,
        glow::COLOR_ATTACHMENT0,
        glow::TEXTURE_2D,
        Some(tex),
        0,
    );
    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_video_helpers() {
        assert!(is_video(Path::new("movie.MP4")));
        assert!(is_video(Path::new("clip.mpeg")));
        assert!(is_video(Path::new("demo.mkv")));
        assert!(is_video(Path::new("old.rmvb")));
        assert!(!is_video(Path::new("photo.jpg")));
        assert!(!is_video(Path::new("plan.dwg")));
        assert_eq!(format_duration(65.2), "01:05");
        assert_eq!(format_duration(3661.0), "01:01:01");
    }

    /// 实机验证 libmpv-2.dll 动态加载、初始化、软件渲染上下文创建与干净销毁
    #[cfg(windows)]
    #[test]
    fn test_libmpv_dynamic_load_and_lifecycle() {
        let Ok(api) = MpvApi::load() else {
            // CI 单元测试若未放置 DLL 则跳过；本机有 libmpv-2.dll 时必走完整验证
            eprintln!("libmpv-2.dll not present in test dir, skipping dynamic load test");
            return;
        };
        unsafe {
            let h = (api.create)();
            assert!(!h.is_null(), "mpv_create must succeed");
            set_option_str(&api, h, "vo", "libmpv");
            set_option_str(&api, h, "ao", "null");
            set_option_str(&api, h, "fbo-format", "rgba16f");
            set_option_str(&api, h, "dither-depth", "auto");
            set_option_str(&api, h, "dither", "fruit");
            assert_eq!((api.initialize)(h), 0, "mpv_initialize must succeed");

            // 校验 4 档 GPU 暗场去色块 (Deband) 属性在真实 libmpv-2.dll 上均合法生效
            for mode in [
                DebandMode::Off,
                DebandMode::Light,
                DebandMode::Standard,
                DebandMode::Strong,
            ] {
                let (on, iter, thr, rng, grn) = mode.mpv_params();
                for &(k, v) in &[
                    ("deband", on),
                    ("deband-iterations", iter),
                    ("deband-threshold", thr),
                    ("deband-range", rng),
                    ("deband-grain", grn),
                ] {
                    let ck = CString::new(k).unwrap();
                    let cv = CString::new(v).unwrap();
                    let r = (api.set_property_string)(h, ck.as_ptr(), cv.as_ptr());
                    assert_eq!(
                        r,
                        0,
                        "mpv_set_property_string({}={}) failed: {}",
                        k,
                        v,
                        api.err_str(r)
                    );
                }
            }

            // 验证软件渲染上下文创建与释放（无需 OpenGL 窗口即可在 headless 测试验证）
            let api_type = CString::new("sw").unwrap();
            let mut params = [
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_API_TYPE,
                    data: api_type.as_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_INVALID,
                    data: ptr::null_mut(),
                },
            ];
            let mut rctx: *mut MpvRenderContext = ptr::null_mut();
            let rc = (api.render_context_create)(&mut rctx, h, params.as_mut_ptr());
            assert_eq!(rc, 0, "mpv_render_context_create(sw) failed: {}", api.err_str(rc));
            assert!(!rctx.is_null());

            (api.render_context_free)(rctx);
            (api.terminate_destroy)(h);
        }
    }

    /// 端到端实机验证：用真实 libmpv-2.dll + fvrescue:// 零拷贝自定义流解码：
    /// 1) 缺末尾 moov 的 99% 残缺 MP4（通过参考视频虚拟合成 FastStart MP4）；
    /// 2) 缺 moov 但含内联 SPS/PPS 的 MP4（无参考文件盲扫 Annex-B）；
    /// 3) 头部含 128KB 全零空洞的未完成文件（零拷贝跳过空洞）；
    /// 4) 验证所有容错参数在 libmpv-2.dll 中均合法生效。
    #[cfg(windows)]
    #[test]
    fn test_libmpv_end_to_end_incomplete_video_rescue() {
        use crate::video_rescue::test_fixtures::{build_complete_tail_moov_mp4, sample_h264_nals};

        let Ok(api) = MpvApi::load() else {
            eprintln!("libmpv-2.dll not present in test dir, skipping rescue integration test");
            return;
        };
        let add_ro = api
            .stream_cb_add_ro
            .expect("libmpv-2.dll must export mpv_stream_cb_add_ro");

        let dir = std::env::temp_dir().join(format!(
            "fastview_mpv_e2e_rescue_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        unsafe {
            let h = (api.create)();
            assert!(!h.is_null());
            set_option_str(&api, h, "vo", "null");
            set_option_str(&api, h, "ao", "null");
            set_option_str(&api, h, "keep-open", "yes");
            assert_eq!((api.initialize)(h), 0);

            let mut registry = Box::new(StreamRegistry::new());
            let proto = CString::new("fvrescue").unwrap();
            let rc = add_ro(
                h,
                proto.as_ptr(),
                (&mut *registry as *mut StreamRegistry) as *mut c_void,
                fv_stream_open_ro,
            );
            assert_eq!(rc, 0, "mpv_stream_cb_add_ro failed: {}", api.err_str(rc));

            // 校验容错配置选项在真实 libmpv 上均返回成功
            for &(k, v) in &[
                ("hwdec", "no"),
                ("index", "recreate"),
                ("force-seekable", "yes"),
                (
                    "demuxer-lavf-o",
                    "fflags=+genpts+igndts+discardcorrupt,err_detect=ignore_err",
                ),
                ("vd-lavc-o", "err_detect=ignore_err"),
            ] {
                let ck = CString::new(k).unwrap();
                let cv = CString::new(v).unwrap();
                let r = (api.set_property_string)(h, ck.as_ptr(), cv.as_ptr());
                assert_eq!(r, 0, "mpv_set_property_string({}={}) failed: {}", k, v, api.err_str(r));
            }

            let load_and_expect_16x16 = |uri: &str, lavf_fmt: Option<&str>| {
                let fk = CString::new("demuxer-lavf-format").unwrap();
                let fv = CString::new(lavf_fmt.unwrap_or("")).unwrap();
                (api.set_property_string)(h, fk.as_ptr(), fv.as_ptr());

                let c0 = CString::new("loadfile").unwrap();
                let c1 = CString::new(uri).unwrap();
                let c2 = CString::new("replace").unwrap();
                let args = [c0.as_ptr(), c1.as_ptr(), c2.as_ptr(), ptr::null()];
                assert_eq!((api.command)(h, args.as_ptr()), 0);

                let mut loaded = false;
                let mut err_seen: Option<String> = None;
                let mut dw = 0i64;
                let mut dh = 0i64;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while std::time::Instant::now() < deadline {
                    let ev = (api.wait_event)(h, 0.05);
                    if ev.is_null() {
                        continue;
                    }
                    let id = (*ev).event_id;
                    if id == MPV_EVENT_FILE_LOADED || id == MPV_EVENT_VIDEO_RECONFIG {
                        loaded = true;
                    } else if id == MPV_EVENT_END_FILE && !(*ev).data.is_null() {
                        let ef = &*((*ev).data as *const MpvEventEndFile);
                        if ef.reason == MPV_END_FILE_REASON_ERROR {
                            err_seen = Some(api.err_str(ef.error));
                            break;
                        }
                    }
                    if loaded {
                        let kw = CString::new("dwidth").unwrap();
                        let kh = CString::new("dheight").unwrap();
                        let mut w = 0i64;
                        let mut ht = 0i64;
                        if (api.get_property)(h, kw.as_ptr(), MPV_FORMAT_INT64, (&mut w as *mut i64) as *mut c_void) >= 0
                            && (api.get_property)(h, kh.as_ptr(), MPV_FORMAT_INT64, (&mut ht as *mut i64) as *mut c_void) >= 0
                            && w > 0
                            && ht > 0
                        {
                            dw = w;
                            dh = ht;
                            break;
                        }
                    }
                }
                assert!(err_seen.is_none(), "uri={} 解码报错: {:?}", uri, err_seen);
                assert!(loaded, "uri={} 未触发 FILE_LOADED", uri);
                assert_eq!((dw, dh), (16, 16), "uri={} 解码分辨率不匹配", uri);
            };

            // 场景 1：缺末尾 moov 的 MP4 + 参考视频零拷贝重建 FastStart MP4
            let full_mp4 = build_complete_tail_moov_mp4(6, false);
            let ref_path = dir.join("ref_complete.mp4");
            std::fs::write(&ref_path, &full_mp4).unwrap();
            let moov_pos = full_mp4.windows(4).position(|w| w == b"moov").unwrap() - 4;
            let broken_mp4 = dir.join("broken_99pct.mp4.!qb");
            std::fs::write(&broken_mp4, &full_mp4[..moov_pos]).unwrap();
            let rep1 = video_rescue::probe_video_file(&broken_mp4);
            let plan1 = video_rescue::build_ref_mp4_rescue(&broken_mp4, &rep1, &ref_path).unwrap();
            let uri1 = registry.register(plan1.spec);
            load_and_expect_16x16(&uri1, plan1.lavf_format);

            // 场景 2：缺 moov 但含内联 SPS/PPS 的 MP4（无参考文件盲扫 Annex-B）
            let iso_dir = dir.join("iso");
            std::fs::create_dir_all(&iso_dir).unwrap();
            let inline_mp4 = build_complete_tail_moov_mp4(5, true);
            let moov2 = inline_mp4.windows(4).position(|w| w == b"moov").unwrap() - 4;
            let inline_broken = iso_dir.join("camera_cut.mp4.part");
            std::fs::write(&inline_broken, &inline_mp4[..moov2]).unwrap();
            let rep2 = video_rescue::probe_video_file(&inline_broken);
            let plan2 = video_rescue::build_auto_rescue_plan(&inline_broken, &rep2, None).unwrap();
            let uri2 = registry.register(plan2.spec);
            load_and_expect_16x16(&uri2, plan2.lavf_format);

            // 场景 3：头部含 128KB 全零空洞的未完成文件 -> 跳过空洞零拷贝直通解码
            let (sps, pps, idr) = sample_h264_nals();
            let mut hole_file = vec![0u8; 128 * 1024];
            for _ in 0..3 {
                hole_file.extend_from_slice(&[0, 0, 0, 1]);
                hole_file.extend_from_slice(&sps);
                hole_file.extend_from_slice(&[0, 0, 0, 1]);
                hole_file.extend_from_slice(&pps);
                hole_file.extend_from_slice(&[0, 0, 0, 1]);
                hole_file.extend_from_slice(&idr);
            }
            let hole_path = iso_dir.join("bt_piece0_missing.crdownload");
            std::fs::write(&hole_path, &hole_file).unwrap();
            let rep3 = video_rescue::probe_video_file(&hole_path);
            let plan3 = video_rescue::build_auto_rescue_plan(&hole_path, &rep3, None).unwrap();
            let uri3 = registry.register(plan3.spec);
            load_and_expect_16x16(&uri3, Some("h264"));

            (api.terminate_destroy)(h);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

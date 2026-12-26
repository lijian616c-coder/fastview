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

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| {
            let lower = s.to_ascii_lowercase();
            VIDEO_EXTENSIONS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// 扫描同目录下的视频文件列表（自然排序）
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
        .filter(|p| p.is_file() && is_video(p))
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
    target: VideoRenderTarget,

    pub path: PathBuf,
    pub siblings: Vec<PathBuf>,
    pub sibling_index: usize,

    pub paused: bool,
    pub time_pos: f64,
    pub duration: f64,
    pub volume: f64,
    pub muted: bool,
    pub speed: f64,
    pub loop_file: bool,
    pub has_frame: bool,
    pub eof_reached: bool,
    pub meta: VideoMeta,
    pub last_error: Option<String>,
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

        // 配置 libmpv 核心参数（硬件解码 + 外部字幕自动加载 + 不弹独立窗口 + 零阻塞时间偏移）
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
            target,
            path: path.to_path_buf(),
            siblings,
            sibling_index,
            paused: false,
            time_pos: 0.0,
            duration: 0.0,
            volume: 100.0,
            muted: false,
            speed: 1.0,
            loop_file: false,
            has_frame: false,
            eof_reached: false,
            meta: VideoMeta {
                file_size,
                render_backend: backend_label,
                ..VideoMeta::default()
            },
            last_error: None,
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

    /// 在已有 libmpv 实例上秒切新视频文件（零重新初始化，毫秒级切换！）
    pub fn load_file(&mut self, path: &Path) {
        self.path = path.to_path_buf();
        self.has_frame = false;
        self.eof_reached = false;
        self.time_pos = 0.0;
        self.duration = 0.0;
        self.last_error = None;
        self.meta.file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        self.meta.width = 0;
        self.meta.height = 0;
        self.meta.audio_tracks.clear();
        self.meta.sub_tracks.clear();

        let path_str = path.to_string_lossy();
        self.run_command(&["loadfile", &path_str, "replace"]);
        self.set_paused(false);
        self.wakeup.dirty.store(true, Ordering::Release);
    }

    /// 每帧非阻塞轮询 libmpv 事件、同步播放进度并在有新帧时渲染到 GPU 纹理
    pub fn poll_and_render(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        // 1. 非阻塞排空全部待处理事件
        let mut need_meta_refresh = false;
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
                MPV_EVENT_FILE_LOADED | MPV_EVENT_VIDEO_RECONFIG | MPV_EVENT_AUDIO_RECONFIG => {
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
                            self.last_error =
                                Some(format!("视频解码或播放出错: {}", self.api.err_str(ef.error)));
                        }
                    }
                },
                _ => {}
            }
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
            assert_eq!((api.initialize)(h), 0, "mpv_initialize must succeed");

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
}

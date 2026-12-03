//! Condemned 2 port: Ruffle behind a C ABI (see include/c2ui.h).
#![allow(clippy::missing_safety_doc, non_camel_case_types)]

use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::ptr;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use ruffle_core::backend::log::LogBackend;
use ruffle_core::backend::navigator::{NullExecutor, NullNavigatorBackend};
use ruffle_core::context::UpdateContext;
use ruffle_core::events::{
    GamepadButton, KeyDescriptor, KeyLocation, LogicalKey, MouseButton, NamedKey, PhysicalKey,
};
use ruffle_core::external::{ExternalInterfaceProvider, Value};
use ruffle_core::limits::ExecutionLimit;
use ruffle_core::tag_utils::movie_from_path;
use ruffle_core::{FloatDuration, Player, PlayerBuilder, PlayerEvent, ViewportDimensions};
use ruffle_render::backend::null::NullRenderer;
use ruffle_render_wgpu::backend::{
    create_wgpu_instance, request_adapter_and_device, WgpuRenderBackend,
};
use ruffle_render_wgpu::descriptors::Descriptors;
use ruffle_render_wgpu::target::TextureTarget;
use ruffle_render_wgpu::wgpu;

// ---------------------------------------------------------------- C types

#[repr(C)]
#[derive(Clone, Copy)]
pub struct c2ui_value {
    pub ty: i32,
    pub b: i32,
    pub n: f64,
    pub s: *const c_char,
    pub items: *const c2ui_value,
    pub keys: *const *const c_char,
    pub count: u32,
}

const T_UNDEFINED: i32 = 0;
const T_NULL: i32 = 1;
const T_BOOL: i32 = 2;
const T_NUMBER: i32 = 3;
const T_STRING: i32 = 4;
const T_LIST: i32 = 5;
const T_OBJECT: i32 = 6;

impl c2ui_value {
    const UNDEFINED: c2ui_value = c2ui_value {
        ty: T_UNDEFINED,
        b: 0,
        n: 0.0,
        s: ptr::null(),
        items: ptr::null(),
        keys: ptr::null(),
        count: 0,
    };
}

pub type c2ui_external_fn = Option<
    unsafe extern "C" fn(
        user: *mut c_void,
        ctx: *mut c2ui_ctx,
        name: *const c_char,
        args: *const c2ui_value,
        argc: u32,
        result: *mut c2ui_value,
    ),
>;
pub type c2ui_log_fn = Option<unsafe extern "C" fn(user: *mut c_void, level: i32, msg: *const c_char)>;

// ---------------------------------------------------------------- marshalling

/// Owns the memory behind c2ui_values handed to C.
#[derive(Default)]
struct Scratch {
    strings: Vec<CString>,
    arrays: Vec<Box<[c2ui_value]>>,
    keys: Vec<Box<[*const c_char]>>,
}

impl Scratch {
    fn clear(&mut self) {
        self.strings.clear();
        self.arrays.clear();
        self.keys.clear();
    }

    fn cstr(&mut self, s: &str) -> *const c_char {
        let c = CString::new(s.replace('\0', "")).unwrap();
        let p = c.as_ptr();
        self.strings.push(c);
        p
    }

    fn to_c(&mut self, v: &Value) -> c2ui_value {
        let mut out = c2ui_value::UNDEFINED;
        match v {
            Value::Undefined => {}
            Value::Null => out.ty = T_NULL,
            Value::Bool(b) => {
                out.ty = T_BOOL;
                out.b = *b as i32;
            }
            Value::Number(n) => {
                out.ty = T_NUMBER;
                out.n = *n;
            }
            Value::String(s) => {
                out.ty = T_STRING;
                out.s = self.cstr(s);
            }
            Value::List(l) => {
                out.ty = T_LIST;
                let items: Box<[c2ui_value]> = l.iter().map(|x| self.to_c(x)).collect();
                out.items = items.as_ptr();
                out.count = items.len() as u32;
                self.arrays.push(items);
            }
            Value::Object(m) => {
                out.ty = T_OBJECT;
                let keys: Box<[*const c_char]> = m.keys().map(|k| self.cstr(k)).collect();
                let items: Box<[c2ui_value]> = m.values().map(|x| self.to_c(x)).collect();
                out.items = items.as_ptr();
                out.keys = keys.as_ptr();
                out.count = items.len() as u32;
                self.arrays.push(items);
                self.keys.push(keys);
            }
        }
        out
    }
}

unsafe fn str_of(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

unsafe fn from_c(v: *const c2ui_value) -> Value {
    let Some(v) = (unsafe { v.as_ref() }) else {
        return Value::Undefined;
    };
    let items = || -> &[c2ui_value] {
        if v.items.is_null() || v.count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(v.items, v.count as usize) }
        }
    };
    match v.ty {
        T_NULL => Value::Null,
        T_BOOL => Value::Bool(v.b != 0),
        T_NUMBER => Value::Number(v.n),
        T_STRING => Value::String(unsafe { str_of(v.s) }),
        T_LIST => Value::List(items().iter().map(|x| unsafe { from_c(x) }).collect()),
        T_OBJECT => {
            let mut m = BTreeMap::new();
            for (i, x) in items().iter().enumerate() {
                let k = if v.keys.is_null() {
                    String::new()
                } else {
                    unsafe { str_of(*v.keys.add(i)) }
                };
                m.insert(k, unsafe { from_c(x) });
            }
            Value::Object(m)
        }
        _ => Value::Undefined,
    }
}

unsafe fn args_of(args: *const c2ui_value, argc: u32) -> Vec<Value> {
    (0..argc as usize)
        .map(|i| unsafe { from_c(args.add(i)) })
        .collect()
}

// ---------------------------------------------------------------- hooks

#[derive(Clone, Copy)]
struct Hooks {
    ext: c2ui_external_fn,
    ext_user: *mut c_void,
    log: c2ui_log_fn,
    log_user: *mut c_void,
}

type SharedHooks = Rc<RefCell<Hooks>>;

pub struct c2ui_ctx {
    context: *mut c_void, // &mut UpdateContext<'_>, valid for the callback only
    scratch: Scratch,
}

struct Provider(SharedHooks);

impl ExternalInterfaceProvider for Provider {
    fn call_method(&self, context: &mut UpdateContext<'_>, name: &str, args: &[Value]) -> Value {
        let h = *self.0.borrow();
        let Some(f) = h.ext else {
            return Value::Undefined;
        };
        let mut arena = Scratch::default();
        let cname = arena.cstr(name);
        let cargs: Vec<c2ui_value> = args.iter().map(|a| arena.to_c(a)).collect();
        let mut ctx = c2ui_ctx {
            context: context as *mut UpdateContext<'_> as *mut c_void,
            scratch: Scratch::default(),
        };
        let mut result = c2ui_value::UNDEFINED;
        unsafe {
            f(h.ext_user, &mut ctx, cname, cargs.as_ptr(), cargs.len() as u32, &mut result);
            from_c(&result)
        }
    }

    fn on_callback_available(&self, _name: &str) {}

    fn get_id(&self) -> Option<String> {
        None
    }
}

struct Log(SharedHooks);

impl Log {
    fn emit(&self, level: i32, m: &str) {
        let h = *self.0.borrow();
        match h.log {
            Some(f) => {
                let c = CString::new(m.replace('\0', "")).unwrap();
                unsafe { f(h.log_user, level, c.as_ptr()) };
            }
            None => eprintln!("[c2ui {}] {m}", if level == 0 { "trace" } else { "warn" }),
        }
    }
}

impl LogBackend for Log {
    fn avm_trace(&self, m: &str) {
        self.emit(0, m);
    }
    fn avm_warning(&self, m: &str) {
        self.emit(1, m);
    }
}

// ---------------------------------------------------------------- handle

pub struct c2ui {
    player: Arc<Mutex<Player>>,
    exec: NullExecutor,
    hooks: SharedHooks,
    scratch: Scratch,
    gpu: bool,
    onload_done: bool,
    movie_w: u32,
    movie_h: u32,
    target_w: u32,
    target_h: u32,
}

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
    // One wgpu device for every movie of the process (2026-12-03): a device per movie never gave all of its memory
    // back, and lithrt opens new HUD movies for each session (death reload, the main menu).
    static SHARED_DESCRIPTORS: RefCell<Option<Arc<Descriptors>>> = const { RefCell::new(None) };
}

fn shared_descriptors() -> Result<Arc<Descriptors>, String> {
    if let Some(d) = SHARED_DESCRIPTORS.with(|c| c.borrow().clone()) {
        return Ok(d);
    }
    let backends = wgpu::Backends::all();
    let instance = create_wgpu_instance(backends, wgpu::BackendOptions::default(), None);
    let (adapter, device, queue) = futures::executor::block_on(request_adapter_and_device(
        backends,
        &instance,
        None,
        wgpu::PowerPreference::HighPerformance,
    ))
    .map_err(|e| e.to_string())?;
    let desc = Arc::new(Descriptors::new(instance, adapter, device, queue));
    SHARED_DESCRIPTORS.with(|c| *c.borrow_mut() = Some(desc.clone()));
    Ok(desc)
}

fn set_error(e: impl std::fmt::Display) {
    LAST_ERROR.with(|l| *l.borrow_mut() = CString::new(e.to_string().replace('\0', "")).unwrap());
}

#[unsafe(no_mangle)]
pub extern "C" fn c2ui_last_error() -> *const c_char {
    LAST_ERROR.with(|l| l.borrow().as_ptr())
}

fn create(path: &str, w: u32, h: u32, flags: u32) -> Result<Box<c2ui>, String> {
    // Debug: C2UI_LOG=<filter> (e.g. warn, ruffle_core=debug) prints Ruffle's tracing to stderr.
    if let Ok(f) = std::env::var("C2UI_LOG") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(f))
            .with_writer(std::io::stderr)
            .try_init();
    }
    let swf = PathBuf::from(path);
    let movie = movie_from_path(&swf, None).map_err(|e| format!("{path}: {e}"))?;
    let (mw, mh) = (
        movie.width().to_pixels() as u32,
        movie.height().to_pixels() as u32,
    );
    let (tw, th) = if w == 0 || h == 0 { (mw, mh) } else { (w, h) };
    let exec = NullExecutor::new();
    let base = swf.parent().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let nav = NullNavigatorBackend::with_base_path(&base, &exec).map_err(|e| e.to_string())?;
    let hooks: SharedHooks = Rc::new(RefCell::new(Hooks {
        ext: None,
        ext_user: ptr::null_mut(),
        log: None,
        log_user: ptr::null_mut(),
    }));
    let gpu = flags & 1 == 0;
    let mut b = PlayerBuilder::new()
        .with_navigator(nav)
        .with_log(Log(hooks.clone()))
        .with_external_interface(Box::new(Provider(hooks.clone())))
        .with_movie(movie)
        .with_viewport_dimensions(tw, th, 1.0)
        .with_autoplay(true);
    if gpu {
        let desc = shared_descriptors()?;
        let target = TextureTarget::new(&desc.device, (tw, th)).map_err(|e| e.to_string())?;
        b = b.with_renderer(WgpuRenderBackend::new(desc, target).map_err(|e| e.to_string())?);
    } else {
        b = b.with_renderer(NullRenderer::new(ViewportDimensions {
            width: tw,
            height: th,
            scale_factor: 1.0,
        }));
    }
    let player = b.build();
    {
        // GFx draws HUD layers over the game: clear to transparent, not the stage colour.
        let mut p = player.lock().unwrap();
        p.set_window_mode("transparent");
    }
    // GFx resolves ImportAssets while it loads the movie; Ruffle fetches them asynchronously, so
    // frame-1 code (system.fla's onLoad attachMovie of ui_prompts' Prompts_Linker) would run
    // before the library arrives.  Preload + drain the loads before the first frame.
    let mut exec = exec;
    // Until the root is preloaded (each import, nested ones included, takes a round; main.swf has
    // five, three of them chained two deep).  Capped: a failed fetch leaves its importer paused.
    for _ in 0..64 {
        let done = player.lock().unwrap().preload(&mut ExecutionLimit::none());
        exec.run();
        if done {
            break;
        }
    }
    Ok(Box::new(c2ui {
        player,
        exec,
        hooks,
        scratch: Scratch::default(),
        gpu,
        onload_done: false,
        movie_w: mw,
        movie_h: mh,
        target_w: tw,
        target_h: th,
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_create(path: *const c_char, w: u32, h: u32, flags: u32) -> *mut c2ui {
    let path = unsafe { str_of(path) };
    match create(&path, w, h, flags) {
        Ok(ui) => Box::into_raw(ui),
        Err(e) => {
            set_error(e);
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_destroy(ui: *mut c2ui) {
    if !ui.is_null() {
        drop(unsafe { Box::from_raw(ui) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_set_external_callback(ui: *mut c2ui, f: c2ui_external_fn, user: *mut c_void) {
    let ui = unsafe { &mut *ui };
    let mut h = ui.hooks.borrow_mut();
    h.ext = f;
    h.ext_user = user;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_set_log_callback(ui: *mut c2ui, f: c2ui_log_fn, user: *mut c_void) {
    let ui = unsafe { &mut *ui };
    let mut h = ui.hooks.borrow_mut();
    h.log = f;
    h.log_user = user;
}

pub type c2ui_translate_fn =
    Option<unsafe extern "C" fn(user: *mut c_void, text: *const c_char) -> *const c_char>;

/// GFx SetTranslator: one translator for every movie (on this thread).  `f` gets a text field's
/// whole text when it starts with '#' and answers the replacement (UTF-8, valid until the next
/// call) or NULL / "" to keep it.  NULL `f` removes it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_set_translator(f: c2ui_translate_fn, user: *mut c_void) {
    let user = user as usize;
    ruffle_core::set_translator(f.map(|f| {
        Box::new(move |text: &str| -> Option<String> {
            let c = CString::new(text.replace('\0', "")).ok()?;
            let r = unsafe { f(user as *mut c_void, c.as_ptr()) };
            (!r.is_null()).then(|| unsafe { str_of(r) })
        }) as ruffle_core::Translator
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_movie_size(ui: *const c2ui, w: *mut u32, h: *mut u32) {
    let ui = unsafe { &*ui };
    unsafe {
        if !w.is_null() {
            *w = ui.movie_w;
        }
        if !h.is_null() {
            *h = ui.movie_h;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_target_size(ui: *const c2ui, w: *mut u32, h: *mut u32) {
    let ui = unsafe { &*ui };
    unsafe {
        if !w.is_null() {
            *w = ui.target_w;
        }
        if !h.is_null() {
            *h = ui.target_h;
        }
    }
}

/// GFx's view SetViewport (the CBaseUI view's vslot 4): a new render target size.  The stage keeps its
/// scale mode (ShowAll) inside it.  0 x 0 = the movie size.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_set_viewport(ui: *mut c2ui, w: u32, h: u32) {
    let ui = unsafe { &mut *ui };
    let (tw, th) = if w == 0 || h == 0 { (ui.movie_w, ui.movie_h) } else { (w, h) };
    if tw == ui.target_w && th == ui.target_h {
        return;
    }
    ui.player.lock().unwrap().set_viewport_dimensions(ViewportDimensions {
        width: tw,
        height: th,
        scale_factor: 1.0,
    });
    ui.target_w = tw;
    ui.target_h = th;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_frame_rate(ui: *const c2ui) -> f64 {
    let ui = unsafe { &*ui };
    ui.player.lock().unwrap().frame_rate()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_advance(ui: *mut c2ui, dt: f64) {
    let ui = unsafe { &mut *ui };
    ui.scratch.clear();
    ui.exec.run();
    let mut p = ui.player.lock().unwrap();
    p.preload(&mut ExecutionLimit::none());
    p.tick(FloatDuration::from_secs(dt.max(0.0)));
    if !ui.onload_done {
        ui.onload_done = p.gfx_root_onload().is_some();
    }
    drop(p);
    ui.exec.run();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_run_frame(ui: *mut c2ui) {
    let ui = unsafe { &mut *ui };
    ui.scratch.clear();
    ui.exec.run();
    let mut p = ui.player.lock().unwrap();
    p.preload(&mut ExecutionLimit::none());
    p.run_frame();
    if !ui.onload_done {
        ui.onload_done = p.gfx_root_onload().is_some();
    }
    drop(p);
    ui.exec.run();
}

fn store(scratch: &mut Scratch, out: *mut c2ui_value, v: &Value) {
    if let Some(o) = unsafe { out.as_mut() } {
        *o = scratch.to_c(v);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_invoke(
    ui: *mut c2ui,
    path: *const c_char,
    args: *const c2ui_value,
    argc: u32,
    out: *mut c2ui_value,
) -> i32 {
    let ui = unsafe { &mut *ui };
    ui.scratch.clear();
    let (path, args) = unsafe { (str_of(path), args_of(args, argc)) };
    let r = ui.player.lock().unwrap().avm1_call(&path, args);
    match r {
        Some(v) => {
            store(&mut ui.scratch, out, &v);
            1
        }
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_set_variable(ui: *mut c2ui, path: *const c_char, v: *const c2ui_value) -> i32 {
    let ui = unsafe { &mut *ui };
    ui.scratch.clear();
    let (path, v) = unsafe { (str_of(path), from_c(v)) };
    ui.player.lock().unwrap().avm1_set(&path, v) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_get_variable(ui: *mut c2ui, path: *const c_char, out: *mut c2ui_value) -> i32 {
    let ui = unsafe { &mut *ui };
    ui.scratch.clear();
    let path = unsafe { str_of(path) };
    let r = ui.player.lock().unwrap().avm1_get(&path);
    match r {
        Some(v) => {
            store(&mut ui.scratch, out, &v);
            1
        }
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_ctx_set_variable(ctx: *mut c2ui_ctx, path: *const c_char, v: *const c2ui_value) -> i32 {
    let ctx = unsafe { &mut *ctx };
    let context = unsafe { &mut *(ctx.context as *mut UpdateContext<'_>) };
    let (path, v) = unsafe { (str_of(path), from_c(v)) };
    ruffle_core::avm1_set_in(context, &path, v) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_ctx_get_variable(ctx: *mut c2ui_ctx, path: *const c_char, out: *mut c2ui_value) -> i32 {
    let ctx = unsafe { &mut *ctx };
    let context = unsafe { &mut *(ctx.context as *mut UpdateContext<'_>) };
    let path = unsafe { str_of(path) };
    match ruffle_core::avm1_get_in(context, &path) {
        Some(v) => {
            store(&mut ctx.scratch, out, &v);
            1
        }
        None => 0,
    }
}

// ---------------------------------------------------------------- input

fn event(ui: &mut c2ui, e: PlayerEvent) {
    ui.scratch.clear();
    ui.player.lock().unwrap().handle_event(e);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_mouse_move(ui: *mut c2ui, x: f64, y: f64) {
    event(unsafe { &mut *ui }, PlayerEvent::MouseMove { x, y });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_mouse_button(ui: *mut c2ui, x: f64, y: f64, button: i32, down: i32) {
    let button = match button {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        _ => MouseButton::Unknown,
    };
    let e = if down != 0 {
        PlayerEvent::MouseDown { x, y, button, index: None }
    } else {
        PlayerEvent::MouseUp { x, y, button }
    };
    event(unsafe { &mut *ui }, e);
}

fn key_of(key: u32) -> Option<(PhysicalKey, LogicalKey)> {
    Some(match key {
        0x10001 => (PhysicalKey::Enter, LogicalKey::Named(NamedKey::Enter)),
        0x10002 => (PhysicalKey::Escape, LogicalKey::Named(NamedKey::Escape)),
        0x10003 => (PhysicalKey::Tab, LogicalKey::Named(NamedKey::Tab)),
        0x10004 => (PhysicalKey::Backspace, LogicalKey::Named(NamedKey::Backspace)),
        0x10005 => (PhysicalKey::ArrowUp, LogicalKey::Named(NamedKey::ArrowUp)),
        0x10006 => (PhysicalKey::ArrowDown, LogicalKey::Named(NamedKey::ArrowDown)),
        0x10007 => (PhysicalKey::ArrowLeft, LogicalKey::Named(NamedKey::ArrowLeft)),
        0x10008 => (PhysicalKey::ArrowRight, LogicalKey::Named(NamedKey::ArrowRight)),
        0x10009 => (PhysicalKey::Space, LogicalKey::Character(' ')),
        0x1000a => (PhysicalKey::ShiftLeft, LogicalKey::Named(NamedKey::Shift)),
        c => (PhysicalKey::Unknown, LogicalKey::Character(char::from_u32(c)?)),
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_key(ui: *mut c2ui, key: u32, down: i32) {
    let Some((physical_key, logical_key)) = key_of(key) else {
        return;
    };
    let key = KeyDescriptor {
        physical_key,
        logical_key,
        key_location: KeyLocation::Standard,
    };
    let ui = unsafe { &mut *ui };
    if down != 0 {
        event(ui, PlayerEvent::KeyDown { key });
        if let LogicalKey::Character(c) = logical_key {
            event(ui, PlayerEvent::TextInput { codepoint: c });
        }
    } else {
        event(ui, PlayerEvent::KeyUp { key });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_pad_button(ui: *mut c2ui, button: u32, down: i32) {
    use GamepadButton::*;
    const MAP: [GamepadButton; 14] = [
        South, East, North, West, LeftTrigger, LeftTrigger2, RightTrigger, RightTrigger2, Select,
        Start, DPadUp, DPadDown, DPadLeft, DPadRight,
    ];
    let Some(&button) = MAP.get(button as usize) else {
        return;
    };
    let e = if down != 0 {
        PlayerEvent::GamepadButtonDown { button }
    } else {
        PlayerEvent::GamepadButtonUp { button }
    };
    event(unsafe { &mut *ui }, e);
}

// ---------------------------------------------------------------- render

#[unsafe(no_mangle)]
pub unsafe extern "C" fn c2ui_render(ui: *mut c2ui, rgba: *mut u8, stride: u32) -> i32 {
    let ui = unsafe { &mut *ui };
    if !ui.gpu || rgba.is_null() {
        return 0;
    }
    let mut p = ui.player.lock().unwrap();
    p.render();
    let Some(r) = <dyn Any>::downcast_mut::<WgpuRenderBackend<TextureTarget>>(p.renderer_mut())
    else {
        return 0;
    };
    let Some(img) = r.capture_frame() else {
        return 0;
    };
    let (w, h) = (img.width() as usize, img.height() as usize);
    let src = img.as_raw();
    for y in 0..h {
        unsafe {
            ptr::copy_nonoverlapping(
                src.as_ptr().add(y * w * 4),
                rgba.add(y * stride as usize),
                w * 4,
            );
        }
    }
    1
}

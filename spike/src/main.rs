// Condemned2 port: Ruffle embedding spike.
// usage: spike <movie.swf> <out.png> [frames]
// Loads a movie with a file navigator (so ImportAssets resolve next to it),
// prints AVM trace()/warnings, runs N frames, renders to a texture, writes PNG.
use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use ruffle_core::backend::log::LogBackend;
use ruffle_core::backend::navigator::{NullExecutor, NullNavigatorBackend};
use ruffle_core::limits::ExecutionLimit;
use ruffle_core::tag_utils::movie_from_path;
use ruffle_core::PlayerBuilder;
use ruffle_render_wgpu::backend::{create_wgpu_instance, request_adapter_and_device, WgpuRenderBackend};
use ruffle_render_wgpu::descriptors::Descriptors;
use ruffle_render_wgpu::target::TextureTarget;
use ruffle_render_wgpu::wgpu;

struct PrintLog;
impl LogBackend for PrintLog {
    fn avm_trace(&self, m: &str) { println!("[trace] {m}"); }
    fn avm_warning(&self, m: &str) { println!("[warn] {m}"); }
}

fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 { return Err(anyhow!("usage: spike <swf> <out.png> [frames]")); }
    let swf = PathBuf::from(&a[1]);
    let frames: u32 = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(5);

    let backends = wgpu::Backends::all();
    let instance = create_wgpu_instance(backends, wgpu::BackendOptions::default(), None);
    let (adapter, device, queue) = futures::executor::block_on(request_adapter_and_device(
        backends, &instance, None, wgpu::PowerPreference::HighPerformance,
    )).map_err(|e| anyhow!(e.to_string()))?;
    let desc = Arc::new(Descriptors::new(instance, adapter, device, queue));

    let movie = movie_from_path(&swf, None).map_err(|e| anyhow!(e.to_string()))?;
    let (w, h) = (movie.width().to_pixels() as u32, movie.height().to_pixels() as u32);
    let target = TextureTarget::new(&desc.device, (w, h)).map_err(|e| anyhow!(e.to_string()))?;
    let mut exec = NullExecutor::new();
    let nav = NullNavigatorBackend::with_base_path(swf.parent().unwrap(), &exec)?;
    let player = PlayerBuilder::new()
        .with_renderer(WgpuRenderBackend::new(desc.clone(), target).map_err(|e| anyhow!(e.to_string()))?)
        .with_navigator(nav)
        .with_log(PrintLog)
        .with_movie(movie)
        .with_viewport_dimensions(w, h, 1.0)
        .with_autoplay(true)
        .build();

    for _ in 0..frames {
        exec.run();
        let mut p = player.lock().unwrap();
        p.preload(&mut ExecutionLimit::none());
        p.run_frame();
    }
    exec.run();
    let mut p = player.lock().unwrap();
    p.render();
    let r = <dyn Any>::downcast_mut::<WgpuRenderBackend<TextureTarget>>(p.renderer_mut()).unwrap();
    let img = r.capture_frame().ok_or_else(|| anyhow!("no frame"))?;
    img.save(&a[2])?;
    println!("wrote {} ({}x{})", a[2], w, h);
    Ok(())
}

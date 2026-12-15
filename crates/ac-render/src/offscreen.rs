//! Drawing without a window: finding a GPU adapter that could draw a frame
//! into an image instead of onto a window's surface.
//!
//! The renderer itself still draws only into an attached window (its frame
//! loop, camera, loader and UI live in the window). What is here is the
//! first step an off-screen frame needs and the one a caller can act on
//! today: whether this computer has an adapter the renderer can run on at
//! all, so a request for an image is refused with a reason instead of
//! failing later.

use crate::gpu::{self, AdapterCandidate};
use crate::surface::block_on;

/// The adapter an off-screen frame would be drawn on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffscreenAdapter {
    /// The adapter's name as the driver reports it.
    pub name: String,
    /// Discrete, integrated, virtual, software (`Cpu`) or other.
    pub device_type: String,
    /// The graphics API it runs on.
    pub backend: String,
    /// How it was chosen (the automatic ranking or `OPENAC_GPU_ADAPTER`).
    pub selection: String,
}

/// The adapter an off-screen frame would use: every adapter wgpu offers
/// without a window, ranked as the window ranks them (or picked by
/// `adapter_override`, as `OPENAC_GPU_ADAPTER` picks the window's), then
/// checked against the limits the renderer needs.
///
/// # Errors
/// No adapter at all, or the chosen one falls short of the renderer's
/// needs; the text says which.
pub fn offscreen_adapter(adapter_override: Option<&str>) -> Result<OffscreenAdapter, String> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::all();
    // As the window: FXC, which ships with Windows, not a dxcompiler.dll found on PATH.
    descriptor.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    let instance = wgpu::Instance::new(descriptor);
    let adapters = block_on(instance.enumerate_adapters(wgpu::Backends::all()));
    let candidates: Vec<AdapterCandidate> = adapters
        .iter()
        .enumerate()
        .map(|(index, a)| {
            let info = a.get_info();
            AdapterCandidate {
                index,
                name: info.name,
                device_type: info.device_type,
                backend: info.backend,
            }
        })
        .collect();
    let Some(choice) = gpu::choose_adapter(&candidates, adapter_override) else {
        return Err(format!(
            "no GPU adapter found (platform {})",
            gpu::platform_name()
        ));
    };
    let adapter = adapters
        .into_iter()
        .nth(choice.index)
        .ok_or_else(|| "the chosen adapter went away".to_owned())?;
    let info = adapter.get_info();
    // Nothing is presented off-screen, so the window's "can present to the
    // surface" requirement does not apply; every limit still does.
    let record = gpu::check_capabilities(&info, &adapter.limits(), adapter.features(), true, None);
    if !record.is_supported() {
        return Err(format!(
            "the adapter {} ({:?}, {:?}) cannot run the renderer: {}",
            info.name,
            info.device_type,
            info.backend,
            record.failures.join("; ")
        ));
    }
    Ok(OffscreenAdapter {
        name: info.name,
        device_type: format!("{:?}", info.device_type),
        backend: format!("{:?}", info.backend),
        selection: choice.reason,
    })
}

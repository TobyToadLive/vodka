//! Frame generation on a second card (`frame_generation_gpu`).
//!
//! The render card draws the title as ever. At each present it lays the
//! interface over the scene into a picture of ours and copies that picture,
//! the scene without the interface, and the frame's depth and motion
//! vectors into buffers placed in heaps shared across adapters
//! (`D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER`; committed cross-adapter buffers
//! are refused on cards of sharing tier 0), then signals a shared fence on
//! its graphics queue. A thread of ours on the second card (the one that
//! drives the screen) waits for that fence on its own queue, copies the
//! buffers into textures of its own, runs AMD FSR frame generation
//! ([`crate::fsrfg`], on its own device) and presents the generated frame,
//! then the real one half a frame later, on a swap chain of its own.
//!
//! Off unless asked (`frame_generation_gpu = auto` or
//! `LARP_FRAME_GENERATION_GPU=auto|<part of a card's name>`) with frame
//! generation asked; `auto` uses a second card only if the window's screen
//! is plugged into it (read from the display devices, which a per-program
//! GPU preference does not remap as it remaps DXGI's outputs). Anything
//! that fails gives up for the run, and presentation goes back to the
//! render card's own paths.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW,
    MonitorFromWindow,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

use crate::host::transition;

/// `frame_generation_gpu`: 0 off, 1 auto.
static ASKED: AtomicU32 = AtomicU32::new(0);

pub fn ask(value: Option<u32>) {
    ASKED.store(value.unwrap_or(0), Relaxed);
}

#[derive(Clone, Debug, PartialEq)]
enum Wanted {
    Off,
    Auto,
    Named(String),
}

fn wanted() -> Wanted {
    if let Ok(v) = std::env::var("LARP_FRAME_GENERATION_GPU") {
        let t = v.trim();
        match t.to_ascii_lowercase().as_str() {
            "" => {}
            "off" | "0" => return Wanted::Off,
            "auto" | "1" | "on" => return Wanted::Auto,
            _ => return Wanted::Named(t.to_owned()),
        }
    }
    if ASKED.load(Relaxed) == 1 { Wanted::Auto } else { Wanted::Off }
}

static GAVE_UP: OnceLock<String> = OnceLock::new();
static RUNNING_ON: OnceLock<String> = OnceLock::new();

/// Gives up for the run; said once.
pub(crate) fn give_up(why: String) {
    if GAVE_UP.set(why.clone()).is_ok() {
        tracing::warn!("second-card frame generation: {why}; the render card presents (and generates, if asked)");
    }
}

/// Whether presents go to the second card (or will, once it is found).
pub(crate) fn wanted_now() -> bool {
    // Only for the generator the settings choose being FSR (as chosen, or
    // as Auto resolves): DLSS and XeSS keep their own path on the render card.
    GAVE_UP.get().is_none()
        && wanted() != Wanted::Off
        && crate::dlssfg::asked_count() > 0
        && !crate::xefg::on()
        && crate::dlssfg::fsr_chosen()
        // Frame Warp warps on the render card's present: asked for (the
        // setting, not whether its backend is ready yet), it keeps it.
        && !crate::framewarp::active()
}

/// Whether the frame's depth and motion vectors are wanted for the second card.
pub(crate) fn wants_inputs() -> bool {
    wanted_now()
}

// Counted since the last line the thread writes.
static REAL: AtomicU64 = AtomicU64::new(0);
static GENERATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);
/// Microseconds the second card took for the generated frames (copy in and generate).
static GEN_US: AtomicU64 = AtomicU64::new(0);

/// Whether the second card generates and presents now.
pub(crate) fn on() -> bool {
    RUNNING_ON.get().is_some() && wanted_now()
}

static RENDER_NAME: OnceLock<String> = OnceLock::new();

/// The render card's name, for the F9 panel (set once the host device is made).
pub(crate) fn note_render_card(name: &str) {
    let _ = RENDER_NAME.set(name.trim().to_owned());
}

fn short_name(name: &str) -> &str {
    name.trim_start_matches("NVIDIA ").trim_start_matches("GeForce ").trim_start_matches("AMD ").trim_start_matches("Radeon ")
}

/// The F9 panel's line: the frame generator that runs, how many frames it
/// shows to each of the title's, and the card it runs on.
pub(crate) fn overlay_line() -> Option<String> {
    if let Some(name) = RUNNING_ON.get().filter(|_| on()) {
        return Some(format!("FSR 2x on {}", short_name(name)));
    }
    let render = RENDER_NAME.get().map_or("the render card", |n| short_name(n));
    if let Some((_, shown_each)) = crate::xefg::status() {
        return Some(format!("XeSS {shown_each}x on {render}"));
    }
    let each = crate::dlssfg::generated_each();
    let generator = crate::dlssfg::running().filter(|_| each > 0)?;
    Some(format!("{} {}x on {render}", generator.name(), each + 1))
}

pub fn status() -> String {
    if let Some(why) = GAVE_UP.get() {
        return format!("Not used: {why}.");
    }
    if let Some(on) = RUNNING_ON.get() {
        return format!("Generating and presenting on {on}.");
    }
    match wanted() {
        Wanted::Off => "Off: the render card generates.".into(),
        _ if crate::dlssfg::asked_count() == 0 => "Frame generation is off.".into(),
        _ => "Starts at the first frame.".into(),
    }
}

fn wide_str(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

fn name_of(desc: &DXGI_ADAPTER_DESC1) -> String {
    wide_str(&desc.Description)
}

/// The name of the adapter the window's screen is plugged into, as the
/// display devices say (not remapped by a per-program GPU preference).
fn screen_adapter(hwnd: HWND) -> Option<String> {
    // SAFETY: plain queries with structures of ours.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, std::ptr::from_mut(&mut info).cast::<MONITORINFO>()).as_bool() {
            return None;
        }
        let device = wide_str(&info.szDevice);
        for i in 0..64 {
            let mut d = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            if !EnumDisplayDevicesW(PCWSTR::null(), i, &mut d, 0).as_bool() {
                break;
            }
            if wide_str(&d.DeviceName).eq_ignore_ascii_case(&device) {
                return Some(wide_str(&d.DeviceString));
            }
        }
        None
    }
}

/// The local texture format a copied input is read in.
fn local_format(f: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match f {
        DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT | DXGI_FORMAT_R32G8X24_TYPELESS
        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_R16_UNORM => DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R16G16_TYPELESS | DXGI_FORMAT_R16G16_FLOAT => DXGI_FORMAT_R16G16_FLOAT,
        DXGI_FORMAT_R32G32_TYPELESS | DXGI_FORMAT_R32G32_FLOAT => DXGI_FORMAT_R32G32_FLOAT,
        DXGI_FORMAT_R16G16B16A16_TYPELESS | DXGI_FORMAT_R16G16B16A16_FLOAT => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R16G16_SNORM | DXGI_FORMAT_R16G16_UNORM | DXGI_FORMAT_R16G16B16A16_SNORM => f,
        _ => return None,
    })
}

/// What a slot holds, where in its buffer.
#[derive(Clone, Copy, PartialEq)]
struct Key {
    size: [u32; 2],
    format: i32,
    scene: i32,
    depth: Option<(u64, u32, i32)>,
    vectors: Option<(u64, u32, i32)>,
}

/// The slots' buffers and where each picture lies in them.
pub(crate) struct Layout {
    id: u64,
    key: Key,
    bytes: u64,
    /// The render card's heaps and the buffers placed in them, one a slot.
    _heaps: Vec<ID3D12Heap>,
    buffers: Vec<ID3D12Resource>,
    /// The heaps' NT handles, closed with the layout.
    handles: Vec<usize>,
    picture: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    hudless: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    depth: Option<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, DXGI_FORMAT)>,
    vectors: Option<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, DXGI_FORMAT)>,
}

// SAFETY: COM objects of free-threaded D3D12 and plain data.
unsafe impl Send for Layout {}
// SAFETY: as above.
unsafe impl Sync for Layout {}

impl Drop for Layout {
    fn drop(&mut self) {
        for &h in &self.handles {
            // SAFETY: handles we made and still own.
            unsafe {
                let _ = CloseHandle(HANDLE(h as *mut std::ffi::c_void));
            }
        }
    }
}

const SLOTS: usize = 3;
const PLACEMENT: u64 = D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT as u64;

fn buffer_desc(bytes: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
        ..Default::default()
    }
}

fn footprint(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC, at: u64) -> (D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u64) {
    let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = 0u64;
    // SAFETY: a plain query.
    unsafe { device.GetCopyableFootprints(desc, 0, 1, at, Some(&mut fp), None, None, Some(&mut total)) };
    (fp, (at + total).div_ceil(PLACEMENT) * PLACEMENT)
}

/// Copies subresource 0 of `texture` into `buffer` at `fp` (`format` overrides
/// the footprint's, for a texture of the same family).
///
/// # Safety
/// An open list; the texture in a copy source state, the buffer in common.
pub(crate) unsafe fn to_buffer(
    list: &ID3D12GraphicsCommandList,
    buffer: &ID3D12Resource,
    mut fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    format: Option<DXGI_FORMAT>,
    texture: &ID3D12Resource,
) {
    if let Some(f) = format {
        fp.Footprint.Format = f;
    }
    // SAFETY: as the caller says; the locations borrow live resources.
    unsafe {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
    }
}

/// # Safety
/// An open list; the texture in copy-destination, the buffer in common.
unsafe fn from_buffer(
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    buffer: &ID3D12Resource,
    mut fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    format: DXGI_FORMAT,
) {
    fp.Footprint.Format = format;
    // SAFETY: as the caller says.
    unsafe {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
    }
}

/// What the second card needs of a frame besides its pictures.
#[derive(Clone, Copy)]
pub(crate) struct Params {
    pub render: [u32; 2],
    pub vectors_scale: [f32; 2],
    pub jitter: [f32; 2],
    pub reset: bool,
    pub planes: [f32; 2],
    pub fov: f32,
    pub depth_inverted: bool,
    pub vectors_jittered: bool,
    pub vectors_at_output: bool,
    pub axes: Option<[[f32; 3]; 4]>,
}

struct Msg {
    layout: Arc<Layout>,
    slot: usize,
    /// The shared fence's value once the slot is written.
    value: u64,
    params: Option<Params>,
    ui: bool,
    at: Instant,
}

/// What the two sides share.
struct Shared {
    /// The second card's fence: a slot is free once it reached the value
    /// the slot was last sent with.
    release: ID3D12Fence,
    dead: AtomicBool,
    why: Mutex<Option<String>>,
}

// SAFETY: free-threaded D3D12 objects and plain data.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

/// A slot being written this frame.
pub(crate) struct Sending {
    layout: Arc<Layout>,
    slot: usize,
}

impl Sending {
    pub(crate) fn buffer(&self) -> &ID3D12Resource {
        &self.layout.buffers[self.slot]
    }
    pub(crate) fn picture(&self) -> D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        self.layout.picture
    }
    pub(crate) fn hudless(&self) -> D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        self.layout.hudless
    }
    pub(crate) fn depth(&self) -> Option<D3D12_PLACED_SUBRESOURCE_FOOTPRINT> {
        self.layout.depth.map(|d| d.0)
    }
    pub(crate) fn vectors(&self) -> Option<D3D12_PLACED_SUBRESOURCE_FOOTPRINT> {
        self.layout.vectors.map(|d| d.0)
    }
}

/// The render card's end of the link, kept by its present.
pub(crate) struct Link {
    tx: Option<SyncSender<Msg>>,
    thread: Option<std::thread::JoinHandle<()>>,
    shared: Arc<Shared>,
    fence: ID3D12Fence,
    value: u64,
    layout: Option<Arc<Layout>>,
    layouts: u64,
    next: usize,
    sent: [u64; SLOTS],
}

// SAFETY: as above.
unsafe impl Send for Link {}

struct Found {
    device: ID3D12Device,
    name: String,
}

fn find(render_luid: windows::Win32::Foundation::LUID, hwnd: HWND) -> Result<Found, String> {
    let want = wanted();
    let screen = screen_adapter(hwnd);
    // SAFETY: plain DXGI enumeration.
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(|e| format!("no DXGI factory ({e})"))?;
        let mut cards = Vec::new();
        let mut render_id = None;
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else { break };
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 || desc.VendorId == 0x1414 {
                continue;
            }
            let render = desc.AdapterLuid.LowPart == render_luid.LowPart && desc.AdapterLuid.HighPart == render_luid.HighPart;
            if render {
                render_id = Some((desc.VendorId, desc.DeviceId, desc.SubSysId));
            }
            cards.push((adapter, desc, render));
        }
        // The render card can be listed more than once (other adapter
        // entries of the same card): none of them is a second card.
        let render_id = render_id.ok_or("the render card is not among DXGI's adapters")?;
        let seen: Vec<String> = cards
            .iter()
            .map(|(_, d, r)| format!("{}{}", name_of(d), if *r { " (renders)" } else { "" }))
            .collect();
        let candidates: Vec<_> =
            cards.into_iter().filter(|(_, d, _)| (d.VendorId, d.DeviceId, d.SubSysId) != render_id).collect();
        let chosen = match &want {
            Wanted::Named(n) => candidates.into_iter().find(|(_, d, _)| name_of(d).to_ascii_lowercase().contains(&n.to_ascii_lowercase())),
            Wanted::Auto => match &screen {
                Some(s) => candidates.into_iter().find(|(_, d, _)| name_of(d).eq_ignore_ascii_case(s)),
                None => None,
            },
            Wanted::Off => None,
        };
        let Some((adapter, desc, _)) = chosen else {
            return Err(format!(
                "no second card fits ({}; the window's screen is on {}; cards: {})",
                match &want {
                    Wanted::Named(n) => format!("asked for one named like \"{n}\""),
                    _ => "auto wants the card the screen is plugged into, other than the render card; plug the screen into the second card".into(),
                },
                screen.as_deref().unwrap_or("?"),
                seen.join(", "),
            ));
        };
        let name = name_of(&desc);
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)
            .map_err(|e| format!("no D3D12 device on {name} ({e})"))?;
        let device = device.ok_or_else(|| format!("no D3D12 device on {name}"))?;
        Ok(Found { device, name })
    }
}

impl Link {
    /// Finds the second card and starts its thread.
    pub(crate) fn start(
        host_device: &ID3D12Device,
        render_luid: windows::Win32::Foundation::LUID,
        render_name: &str,
        hwnd: HWND,
    ) -> Result<Link, String> {
        crate::ffx::prepare().map_err(|e| format!("no FidelityFX runtime ({e})"))?;
        let Found { device, name } = find(render_luid, hwnd)?;
        // SAFETY: plain object creation and sharing between our two devices.
        let (fence, theirs, queue, release) = unsafe {
            let fence: ID3D12Fence = host_device
                .CreateFence(0, D3D12_FENCE_FLAG_SHARED | D3D12_FENCE_FLAG_SHARED_CROSS_ADAPTER)
                .map_err(|e| format!("no shared fence ({e})"))?;
            let handle = host_device
                .CreateSharedHandle(&fence, None, GENERIC_ALL.0, PCWSTR::null())
                .map_err(|e| format!("the fence could not be shared ({e})"))?;
            let mut theirs: Option<ID3D12Fence> = None;
            let opened = device.OpenSharedHandle(handle, &mut theirs);
            let _ = CloseHandle(handle);
            opened.map_err(|e| format!("{name} could not open the shared fence ({e})"))?;
            let theirs = theirs.ok_or("no shared fence on the second card")?;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .map_err(|e| format!("no queue on {name} ({e})"))?;
            let release: ID3D12Fence =
                device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| format!("no fence on {name} ({e})"))?;
            (fence, theirs, queue, release)
        };
        let shared = Arc::new(Shared { release, dead: AtomicBool::new(false), why: Mutex::new(None) });
        let (tx, rx) = sync_channel::<Msg>(2);
        let second = Second::new(device, queue, theirs, shared.clone(), hwnd, name.clone())?;
        let thread = std::thread::Builder::new()
            .name("second-card frame generation".into())
            .spawn(move || second.run(rx))
            .map_err(|e| format!("no thread ({e})"))?;
        tracing::info!(
            render = render_name,
            second = %name,
            "second-card frame generation: the render card renders; the second card generates (FSR) and presents"
        );
        let _ = RUNNING_ON.set(name);
        Ok(Link { tx: Some(tx), thread: Some(thread), shared, fence, value: 0, layout: None, layouts: 0, next: 0, sent: [0; SLOTS] })
    }

    fn dead(&self) -> Option<String> {
        self.shared.dead.load(Relaxed).then(|| {
            self.shared.why.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| "the second card's thread ended".into())
        })
    }

    /// Waits until the second card has copied out of `slot`.
    fn wait_free(&self, slot: usize) -> Result<(), String> {
        let want = self.sent[slot];
        let started = Instant::now();
        // SAFETY: plain fence queries.
        while unsafe { self.shared.release.GetCompletedValue() } < want {
            if let Some(why) = self.dead() {
                return Err(why);
            }
            if started.elapsed() > Duration::from_secs(2) {
                return Err("the second card held a slot for two seconds".into());
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        Ok(())
    }

    /// The slot to write this frame, its buffers made for these pictures.
    pub(crate) fn begin(
        &mut self,
        device: &ID3D12Device,
        size: [u32; 2],
        format: DXGI_FORMAT,
        scene: &D3D12_RESOURCE_DESC,
        inputs: Option<(&D3D12_RESOURCE_DESC, &D3D12_RESOURCE_DESC)>,
    ) -> Result<Sending, String> {
        if let Some(why) = self.dead() {
            return Err(why);
        }
        let key = Key {
            size,
            format: format.0,
            scene: scene.Format.0,
            depth: inputs.map(|(d, _)| (d.Width, d.Height, d.Format.0)),
            vectors: inputs.map(|(_, v)| (v.Width, v.Height, v.Format.0)),
        };
        // Inputs missing this frame keep the layout that has room for them.
        let fits = self.layout.as_ref().is_some_and(|l| {
            l.key.size == key.size
                && l.key.format == key.format
                && l.key.scene == key.scene
                && (key.depth.is_none() || (l.key.depth == key.depth && l.key.vectors == key.vectors))
        });
        if !fits {
            for s in 0..SLOTS {
                self.wait_free(s)?;
            }
            self.layout = Some(Arc::new(self.make_layout(device, key, scene, inputs)?));
        }
        let slot = self.next;
        self.next = (self.next + 1) % SLOTS;
        self.wait_free(slot)?;
        Ok(Sending { layout: self.layout.clone().ok_or("no layout")?, slot })
    }

    fn make_layout(
        &mut self,
        device: &ID3D12Device,
        key: Key,
        scene: &D3D12_RESOURCE_DESC,
        inputs: Option<(&D3D12_RESOURCE_DESC, &D3D12_RESOURCE_DESC)>,
    ) -> Result<Layout, String> {
        let picture_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(key.size[0]),
            Height: key.size[1],
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT(key.format),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let (picture, at) = footprint(device, &picture_desc, 0);
        let mut scene1 = *scene;
        scene1.MipLevels = 1;
        let (hudless, mut at) = footprint(device, &scene1, at);
        let mut depth = None;
        let mut vectors = None;
        if let Some((d, v)) = inputs {
            let lf = local_format(d.Format).ok_or_else(|| format!("a depth format of {} it cannot copy", d.Format.0))?;
            let (fp, next) = footprint(device, d, at);
            depth = Some((fp, lf));
            at = next;
            let lf = local_format(v.Format).ok_or_else(|| format!("a motion vector format of {} it cannot copy", v.Format.0))?;
            let (fp, next) = footprint(device, v, at);
            vectors = Some((fp, lf));
            at = next;
        }
        let bytes = at.div_ceil(65536) * 65536;
        let desc = buffer_desc(bytes);
        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: bytes,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_SHARED | D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER,
        };
        let mut heaps = Vec::new();
        let mut buffers = Vec::new();
        let mut handles = Vec::new();
        for _ in 0..SLOTS {
            // SAFETY: plain creation and sharing of a heap and a buffer in it.
            unsafe {
                let mut heap: Option<ID3D12Heap> = None;
                device
                    .CreateHeap(&heap_desc, &mut heap)
                    .map_err(|e| format!("no shared heap of {bytes} bytes ({e})"))?;
                let heap = heap.ok_or("no shared heap")?;
                let mut made: Option<ID3D12Resource> = None;
                device
                    .CreatePlacedResource(&heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made)
                    .map_err(|e| format!("no shared buffer of {bytes} bytes ({e})"))?;
                let h = device
                    .CreateSharedHandle(&heap, None, GENERIC_ALL.0, PCWSTR::null())
                    .map_err(|e| format!("the heap could not be shared ({e})"))?;
                handles.push(h.0 as usize);
                buffers.push(made.ok_or("no shared buffer")?);
                heaps.push(heap);
            }
        }
        self.layouts += 1;
        tracing::info!(
            width = key.size[0],
            height = key.size[1],
            format = key.format,
            slot_mib = bytes >> 20,
            depth_and_vectors = depth.is_some(),
            "second-card frame generation: shared buffers made"
        );
        Ok(Layout { id: self.layouts, key, bytes, _heaps: heaps, buffers, handles, picture, hudless, depth, vectors })
    }

    /// The slot was written by lists already sent to `queue`: signal and send.
    pub(crate) fn send(&mut self, queue: &ID3D12CommandQueue, sending: Sending, params: Option<Params>, ui: bool) -> Result<(), String> {
        self.value += 1;
        // SAFETY: our fence on the queue that wrote the slot.
        unsafe { queue.Signal(&self.fence, self.value) }.map_err(|e| format!("the shared fence could not be signalled ({e})"))?;
        self.sent[sending.slot] = self.value;
        let mut msg = Msg { layout: sending.layout, slot: sending.slot, value: self.value, params, ui, at: Instant::now() };
        let started = Instant::now();
        let tx = self.tx.as_ref().ok_or("stopped")?;
        loop {
            match tx.try_send(msg) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(m)) => {
                    if let Some(why) = self.dead() {
                        return Err(why);
                    }
                    if started.elapsed() > Duration::from_secs(1) {
                        return Err("the second card fell a second behind".into());
                    }
                    msg = m;
                    std::thread::sleep(Duration::from_micros(200));
                }
                Err(TrySendError::Disconnected(_)) => return Err(self.dead().unwrap_or_else(|| "the second card's thread ended".into())),
            }
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // The thread ends when the channel closes, giving up the window.
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The second card's textures for one size and format.
struct Textures {
    key: Key,
    /// Two of each: the present queue shows one set while the work queue
    /// fills the other.
    picture: [ID3D12Resource; SETS],
    hudless: ID3D12Resource,
    generated: [ID3D12Resource; SETS],
    depth: Option<ID3D12Resource>,
    vectors: Option<ID3D12Resource>,
}

const REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
/// Texture sets in flight between the work queue and the present queue.
const SETS: usize = 3;

struct OwnList {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    done: u64,
}

struct Second {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    cross: ID3D12Fence,
    fence: ID3D12Fence,
    value: u64,
    event: HANDLE,
    shared: Arc<Shared>,
    hwnd: HWND,
    name: String,
    swap: Option<(IDXGISwapChain3, [u32; 2], DXGI_FORMAT)>,
    tearing: bool,
    lists: Vec<OwnList>,
    layout: u64,
    _opened_heaps: Vec<ID3D12Heap>,
    opened: Vec<ID3D12Resource>,
    textures: Option<Textures>,
    context: Option<(crate::fsrfg::Context, u32, [u32; 2], [u32; 2], DXGI_FORMAT)>,
    interval: Duration,
    last: Option<Instant>,
    /// When the last frame was made on this card (pacing is timed from these).
    done_at: Option<Instant>,
    anew: bool,
    failures: u32,
    logged: Instant,
    /// The queue that only copies to the back buffer and presents, so a
    /// present never waits behind the next frame's work (or the render
    /// card's fence that work waits for).
    pq: ID3D12CommandQueue,
    pfence: ID3D12Fence,
    pvalue: u64,
    plists: Vec<OwnList>,
    /// The texture set the next frame fills, and the present-queue value
    /// after which each set is free again.
    set: usize,
    set_free: [u64; SETS],
    /// Show the head frame at once (its set is wanted again).
    hurry: bool,
    shows: std::collections::VecDeque<Show>,
}

/// A frame submitted on the work queue, waiting to be shown.
struct Show {
    made: u64,
    set: usize,
    generated: bool,
    gen_shown: bool,
    real_ready: bool,
    due: Option<Instant>,
    /// When its work was submitted (make_ms: submit to made).
    asked: Instant,
    /// The shared fence's value once the render card has handed the frame
    /// over, and when this side first saw it reached (the second card's own
    /// time runs from there).
    cross_value: u64,
    crossed: Option<Instant>,
}

/// What the second card adds to a real frame's way to the screen, in
/// microseconds (smoothed): its own work after the render card's hand-over,
/// and the half frame the real frame is held for the generated one.
static WORK_US: AtomicU64 = AtomicU64::new(0);
static HOLD_US: AtomicU64 = AtomicU64::new(0);

fn smooth(into: &AtomicU64, us: u64) {
    let was = into.load(Relaxed);
    into.store(if was == 0 { us } else { (was * 7 + us) / 8 }, Relaxed);
}

/// The F9 panel's line: the time the second card adds to each real frame.
pub(crate) fn overlay_delay() -> Option<String> {
    if !on() {
        return None;
    }
    let (work, hold) = (WORK_US.load(Relaxed) as f64 / 1e3, HOLD_US.load(Relaxed) as f64 / 1e3);
    (work + hold > 0.0).then(|| format!("+{:.1} ms  ({work:.1} gen, {hold:.1} pace)", work + hold))
}

// SAFETY: moved once into its thread.
unsafe impl Send for Second {}

impl Second {
    fn new(
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        cross: ID3D12Fence,
        shared: Arc<Shared>,
        hwnd: HWND,
        name: String,
    ) -> Result<Second, String> {
        // SAFETY: plain object creation.
        let (fence, event, pq, pfence) = unsafe {
            let qdesc = D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0,
                ..Default::default()
            };
            (
                device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| format!("no fence ({e})"))?,
                CreateEventW(None, false, false, None).map_err(|e| format!("no event ({e})"))?,
                device.CreateCommandQueue::<ID3D12CommandQueue>(&qdesc).map_err(|e| format!("no present queue ({e})"))?,
                device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| format!("no fence ({e})"))?,
            )
        };
        Ok(Second {
            device,
            queue,
            cross,
            fence,
            value: 0,
            event,
            shared,
            hwnd,
            name,
            swap: None,
            tearing: false,
            lists: Vec::new(),
            layout: 0,
            _opened_heaps: Vec::new(),
            opened: Vec::new(),
            textures: None,
            context: None,
            interval: Duration::from_micros(33_333),
            last: None,
            done_at: None,
            anew: true,
            failures: 0,
            logged: Instant::now(),
            pq,
            pfence,
            pvalue: 0,
            plists: Vec::new(),
            set: 0,
            set_free: [0; SETS],
            hurry: false,
            shows: std::collections::VecDeque::new(),
        })
    }

    fn run(mut self, rx: Receiver<Msg>) {
        if let Err(why) = self.pump(&rx) {
            *self.shared.why.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.clone());
            self.shared.dead.store(true, Relaxed);
            tracing::error!("second-card frame generation on {}: {why}", self.name);
        }
        self.idle();
        // Release the window before the render card makes its own swap chain.
        self.context = None;
        self.swap = None;
        // SAFETY: our event.
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }

    /// Submits each frame's work the moment it arrives and shows frames on
    /// the present queue at their times, neither waiting for the other.
    fn pump(&mut self, rx: &Receiver<Msg>) -> Result<(), String> {
        use std::sync::mpsc::TryRecvError;
        loop {
            loop {
                match rx.try_recv() {
                    Ok(m) => self.frame(m)?,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            let wake = self.advance()?;
            self.report();
            match wake {
                None => match rx.recv() {
                    Ok(m) => self.frame(m)?,
                    Err(_) => return Ok(()),
                },
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    if left > Duration::from_micros(1500) {
                        std::thread::sleep(Duration::from_millis(1));
                    } else if left > Duration::from_micros(300) {
                        std::thread::sleep(Duration::from_micros(200));
                    } else {
                        std::hint::spin_loop();
                    }
                }
            }
        }
    }

    /// Notes when each waiting frame's hand-over from the render card completed.
    fn note_crossed(&mut self, now: Instant) {
        // SAFETY: a plain query of the shared fence.
        let reached = unsafe { self.cross.GetCompletedValue() };
        for h in self.shows.iter_mut().filter(|h| h.crossed.is_none() && reached >= h.cross_value) {
            h.crossed = Some(now);
        }
    }

    /// Shows what is ready; returns when to look again (None: nothing waits).
    fn advance(&mut self) -> Result<Option<Instant>, String> {
        self.note_crossed(Instant::now());
        loop {
            let Some(h) = self.shows.front() else { return Ok(None) };
            let (made, set, generated, gen_shown, real_ready, due, asked) =
                (h.made, h.set, h.generated, h.gen_shown, h.real_ready, h.due, h.asked);
            let now = Instant::now();
            if !gen_shown && due.is_none() {
                // When the render card's hand-over completes (the shared fence).
                self.note_crossed(now);
                // SAFETY: a plain query.
                if unsafe { self.fence.GetCompletedValue() } < made {
                    return Ok(Some(now + Duration::from_micros(500)));
                }
                let crossed = self.shows.front().and_then(|h| h.crossed).unwrap_or(now);
                smooth(&WORK_US, now.duration_since(crossed).as_micros() as u64);
                // Made: pace from when frames finish on the cards.
                if let Some(before) = self.done_at.replace(now) {
                    let step = now.duration_since(before).clamp(Duration::from_millis(8), Duration::from_millis(100));
                    self.interval = (self.interval * 3 + step) / 4;
                }
                if generated {
                    GEN_US.fetch_add(now.duration_since(asked).as_micros() as u64, Relaxed);
                    let generated = self.textures.as_ref().ok_or("no textures")?.generated[set].clone();
                    self.copy_to_back(&generated, D3D12_RESOURCE_STATE_COPY_SOURCE)?;
                    self.present()?;
                    GENERATED.fetch_add(1, Relaxed);
                    // The real frame goes into the next back buffer now and
                    // is shown half a frame later.
                    let picture = self.textures.as_ref().ok_or("no textures")?.picture[set].clone();
                    self.copy_to_back(&picture, REST)?;
                    let h = self.shows.front_mut().ok_or("no frame")?;
                    h.gen_shown = true;
                    h.real_ready = true;
                    h.due = Some(now + self.interval / 2);
                    smooth(&HOLD_US, (self.interval / 2).as_micros() as u64);
                    continue;
                }
                let h = self.shows.front_mut().ok_or("no frame")?;
                h.due = Some(now);
                continue;
            }
            // Behind (a later frame is already made): show this one at once.
            // SAFETY: a plain query.
            let behind = self.hurry || self.shows.get(1).is_some_and(|n| unsafe { self.fence.GetCompletedValue() } >= n.made);
            if let Some(at) = due.filter(|&at| at > now && !behind) {
                return Ok(Some(at));
            }
            if !real_ready {
                let picture = self.textures.as_ref().ok_or("no textures")?.picture[set].clone();
                self.copy_to_back(&picture, REST)?;
            }
            self.present()?;
            REAL.fetch_add(1, Relaxed);
            self.pvalue += 1;
            // SAFETY: our present queue and fence.
            unsafe { self.pq.Signal(&self.pfence, self.pvalue) }.map_err(|e| format!("signal ({e})"))?;
            self.set_free[set] = self.pvalue;
            self.shows.pop_front();
        }
    }

    /// Copies `from` (resting in `rest`) to the back buffer on the present queue.
    fn copy_to_back(&mut self, from: &ID3D12Resource, rest: D3D12_RESOURCE_STATES) -> Result<(), String> {
        let i = self.plist()?;
        let list = self.plists[i].list.clone();
        // SAFETY: an open list; `from` was made on the work queue before the
        // present queue looked (its fence reached the frame's value).
        unsafe {
            if rest != D3D12_RESOURCE_STATE_COPY_SOURCE {
                list.ResourceBarrier(&[transition(from, rest, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            self.to_back(&list, from)?;
            if rest != D3D12_RESOURCE_STATE_COPY_SOURCE {
                list.ResourceBarrier(&[transition(from, D3D12_RESOURCE_STATE_COPY_SOURCE, rest)]);
            }
        }
        self.pvalue += 1;
        let l = &mut self.plists[i];
        // SAFETY: a list of ours, recorded.
        unsafe {
            l.list.Close().map_err(|e| format!("a list did not close ({e})"))?;
            self.pq.ExecuteCommandLists(&[Some(l.list.cast().map_err(|e| e.to_string())?)]);
            self.pq.Signal(&self.pfence, self.pvalue).map_err(|e| format!("signal ({e})"))?;
        }
        l.done = self.pvalue;
        Ok(())
    }

    /// An open present-queue list whose last run has finished.
    fn plist(&mut self) -> Result<usize, String> {
        // SAFETY: a plain query.
        let done = unsafe { self.pfence.GetCompletedValue() };
        let i = match self.plists.iter().position(|l| l.done <= done) {
            Some(i) => i,
            None if self.plists.len() < 8 => {
                // SAFETY: plain object creation.
                let made = unsafe {
                    let allocator: ID3D12CommandAllocator =
                        self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(|e| e.to_string())?;
                    let list: ID3D12GraphicsCommandList = self
                        .device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                        .map_err(|e| e.to_string())?;
                    list.Close().map_err(|e| e.to_string())?;
                    OwnList { allocator, list, done: 0 }
                };
                self.plists.push(made);
                self.plists.len() - 1
            }
            None => {
                let oldest = self.plists.iter().map(|l| l.done).min().unwrap_or(0);
                self.pwait(oldest);
                self.plists.iter().position(|l| l.done <= oldest).unwrap_or(0)
            }
        };
        let l = &self.plists[i];
        // SAFETY: its last run has finished.
        unsafe {
            l.allocator.Reset().map_err(|e| format!("allocator reset ({e})"))?;
            l.list.Reset(&l.allocator, None).map_err(|e| format!("list reset ({e})"))?;
        }
        Ok(i)
    }

    fn pwait(&self, value: u64) {
        // SAFETY: our fence and event.
        unsafe {
            if self.pfence.GetCompletedValue() < value && self.pfence.SetEventOnCompletion(value, self.event).is_ok() {
                WaitForSingleObject(self.event, 2000);
            }
        }
    }

    fn report(&mut self) {
        let secs = self.logged.elapsed().as_secs_f64();
        if secs < 10.0 {
            return;
        }
        self.logged = Instant::now();
        let real = REAL.swap(0, Relaxed) as f64;
        let generated = GENERATED.swap(0, Relaxed) as f64;
        tracing::info!(
            card = %self.name,
            real_fps = format_args!("{:.1}", real / secs),
            generated_fps = format_args!("{:.1}", generated / secs),
            shown_fps = format_args!("{:.1}", (real + generated) / secs),
            failed = FAILED.swap(0, Relaxed),
            skipped = SKIPPED.swap(0, Relaxed),
            make_ms = format_args!("{:.1}", GEN_US.swap(0, Relaxed) as f64 / 1e3 / generated.max(1.0)),
            interval_ms = format_args!("{:.1}", self.interval.as_secs_f64() * 1e3),
            "second-card frame generation"
        );
    }

    fn wait(&self, value: u64) {
        // SAFETY: our fence and event.
        unsafe {
            if self.fence.GetCompletedValue() < value && self.fence.SetEventOnCompletion(value, self.event).is_ok() {
                WaitForSingleObject(self.event, 2000);
            }
        }
    }

    fn idle(&mut self) {
        self.value += 1;
        // SAFETY: our queue and fence.
        if unsafe { self.queue.Signal(&self.fence, self.value) }.is_ok() {
            self.wait(self.value);
        }
        self.pvalue += 1;
        // SAFETY: our present queue and fence.
        if unsafe { self.pq.Signal(&self.pfence, self.pvalue) }.is_ok() {
            self.pwait(self.pvalue);
        }
    }

    /// An open list whose last run has finished.
    fn list(&mut self) -> Result<usize, String> {
        // SAFETY: a plain query.
        let done = unsafe { self.fence.GetCompletedValue() };
        let i = match self.lists.iter().position(|l| l.done <= done) {
            Some(i) => i,
            None if self.lists.len() < 4 => {
                // SAFETY: plain object creation.
                let made = unsafe {
                    let allocator: ID3D12CommandAllocator =
                        self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(|e| e.to_string())?;
                    let list: ID3D12GraphicsCommandList = self
                        .device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                        .map_err(|e| e.to_string())?;
                    list.Close().map_err(|e| e.to_string())?;
                    OwnList { allocator, list, done: 0 }
                };
                self.lists.push(made);
                self.lists.len() - 1
            }
            None => {
                let oldest = self.lists.iter().map(|l| l.done).min().unwrap_or(0);
                self.wait(oldest);
                self.lists.iter().position(|l| l.done <= oldest).unwrap_or(0)
            }
        };
        let l = &self.lists[i];
        // SAFETY: its last run has finished.
        unsafe {
            l.allocator.Reset().map_err(|e| format!("allocator reset ({e})"))?;
            l.list.Reset(&l.allocator, None).map_err(|e| format!("list reset ({e})"))?;
        }
        Ok(i)
    }

    fn execute(&mut self, i: usize) -> Result<(), String> {
        self.value += 1;
        let l = &mut self.lists[i];
        // SAFETY: a list of ours, recorded.
        unsafe {
            l.list.Close().map_err(|e| format!("a list did not close ({e})"))?;
            self.queue.ExecuteCommandLists(&[Some(l.list.cast().map_err(|e| e.to_string())?)]);
            self.queue.Signal(&self.fence, self.value).map_err(|e| format!("signal ({e})"))?;
        }
        l.done = self.value;
        Ok(())
    }

    fn texture(&self, size: [u64; 2], format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> Result<ID3D12Resource, String> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: size[0],
            Height: size[1] as u32,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: flags,
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        unsafe { self.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made) }
            .map_err(|e| format!("no texture {}x{} format {} ({e})", size[0], size[1], format.0))?;
        made.ok_or_else(|| "no texture".into())
    }

    fn swap_chain(&mut self, size: [u32; 2], format: DXGI_FORMAT) -> Result<(), String> {
        let flags = |t: bool| if t { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING } else { DXGI_SWAP_CHAIN_FLAG(0) };
        if let Some((chain, s, f)) = &mut self.swap {
            if *s == size && *f == format {
                return Ok(());
            }
            let chain = chain.clone();
            self.idle();
            // SAFETY: no back buffer is held and the queue is idle.
            unsafe { chain.ResizeBuffers(3, size[0], size[1], format, flags(self.tearing)) }
                .map_err(|e| format!("the swap chain could not be resized ({e})"))?;
            crate::hdr::apply_swap_chain(&chain, format);
            self.swap = Some((chain, size, format));
            tracing::info!(width = size[0], height = size[1], format = format.0, "second-card frame generation: swap chain resized");
            return Ok(());
        }
        // SAFETY: plain object creation for the title's window.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(|e| e.to_string())?;
            let mut tearing = windows::core::BOOL(0);
            let asked = factory.cast::<IDXGIFactory5>().and_then(|f| {
                f.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    std::ptr::from_mut(&mut tearing).cast(),
                    std::mem::size_of::<windows::core::BOOL>() as u32,
                )
            });
            let no_tearing = std::env::var("LARP_NO_TEARING")
                .ok()
                .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"));
            self.tearing = asked.is_ok() && tearing.as_bool() && !no_tearing;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size[0],
                Height: size[1],
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 3,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                Flags: flags(self.tearing).0 as u32,
                ..Default::default()
            };
            let chain = factory
                .CreateSwapChainForHwnd(&self.pq, self.hwnd, &desc, None, None)
                .and_then(|c| c.cast::<IDXGISwapChain3>())
                .map_err(|e| format!("no swap chain for the window on {} ({e})", self.name))?;
            let _ = factory.MakeWindowAssociation(self.hwnd, DXGI_MWA_NO_ALT_ENTER);
            crate::hdr::apply_swap_chain(&chain, format);
            tracing::info!(
                width = size[0],
                height = size[1],
                format = format.0,
                tearing = self.tearing,
                card = %self.name,
                "second-card frame generation: presenting to the window"
            );
            self.swap = Some((chain, size, format));
        }
        Ok(())
    }

    fn present(&self) -> Result<(), String> {
        let Some((chain, ..)) = &self.swap else { return Ok(()) };
        let (interval, flags) = if crate::host::vsync_requested() {
            (1, DXGI_PRESENT(0))
        } else if self.tearing {
            (0, DXGI_PRESENT_ALLOW_TEARING)
        } else {
            (0, DXGI_PRESENT(0))
        };
        // SAFETY: our swap chain.
        let hr = unsafe { chain.Present(interval, flags) };
        // The F9 panel counts what the screen is given (real and generated).
        crate::overlay::perf::presented();
        if hr.is_err() {
            // SAFETY: a plain query.
            let removed = unsafe { self.device.GetDeviceRemovedReason() };
            if removed.is_err() {
                return Err(format!("the second card was removed ({removed:?}); present {hr:?}"));
            }
            tracing::debug!(?hr, "second-card frame generation: a present failed");
        }
        Ok(())
    }

    /// Copies `from` to the back buffer the next present shows.
    ///
    /// # Safety
    /// An open list; `from` in a copy-source state.
    unsafe fn to_back(&self, list: &ID3D12GraphicsCommandList, from: &ID3D12Resource) -> Result<(), String> {
        let Some((chain, ..)) = &self.swap else { return Ok(()) };
        // SAFETY: our swap chain and an open list.
        unsafe {
            let back: ID3D12Resource =
                chain.GetBuffer(chain.GetCurrentBackBufferIndex()).map_err(|e| format!("no back buffer ({e})"))?;
            list.ResourceBarrier(&[transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_DEST)]);
            list.CopyResource(&back, from);
            list.ResourceBarrier(&[transition(&back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT)]);
        }
        Ok(())
    }

    fn open_layout(&mut self, layout: &Layout) -> Result<(), String> {
        self.idle();
        self.opened.clear();
        self._opened_heaps.clear();
        let desc = buffer_desc(layout.bytes);
        for &h in &layout.handles {
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: a handle the render card's device made and keeps open.
            unsafe { self.device.OpenSharedHandle(HANDLE(h as *mut std::ffi::c_void), &mut heap) }
                .map_err(|e| format!("the shared heap could not be opened ({e})"))?;
            let heap = heap.ok_or("no shared heap")?;
            let mut r: Option<ID3D12Resource> = None;
            // SAFETY: a buffer of the heap's size at its start, as on the render card.
            unsafe { self.device.CreatePlacedResource(&heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r) }
                .map_err(|e| format!("no buffer in the shared heap ({e})"))?;
            self.opened.push(r.ok_or("no shared buffer")?);
            self._opened_heaps.push(heap);
        }
        self.layout = layout.id;
        Ok(())
    }

    /// Submits a frame's work on the work queue (copy in, generate) and
    /// queues it to be shown; returns at once.
    fn frame(&mut self, m: Msg) -> Result<(), String> {
        self.last = Some(m.at);
        let key = m.layout.key;
        let size = key.size;
        let format = DXGI_FORMAT(key.format);
        if self.layout != m.layout.id {
            self.open_layout(&m.layout)?;
        }
        if self.textures.as_ref().is_none_or(|t| t.key != key) {
            self.idle();
            // Frames not yet shown used the old textures.
            self.shows.clear();
            self.done_at = None;
            let s = [u64::from(size[0]), u64::from(size[1])];
            let depth = match (m.layout.depth, key.depth) {
                (Some((_, f)), Some((w, h, _))) => Some(self.texture([w, u64::from(h)], f, D3D12_RESOURCE_FLAG_NONE, REST)?),
                _ => None,
            };
            let vectors = match (m.layout.vectors, key.vectors) {
                (Some((_, f)), Some((w, h, _))) => Some(self.texture([w, u64::from(h)], f, D3D12_RESOURCE_FLAG_NONE, REST)?),
                _ => None,
            };
            self.textures = Some(Textures {
                key,
                picture: [
                    self.texture(s, format, D3D12_RESOURCE_FLAG_NONE, REST)?,
                    self.texture(s, format, D3D12_RESOURCE_FLAG_NONE, REST)?,
                    self.texture(s, format, D3D12_RESOURCE_FLAG_NONE, REST)?,
                ],
                hudless: self.texture(s, format, D3D12_RESOURCE_FLAG_NONE, REST)?,
                generated: [
                    self.texture(s, format, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)?,
                    self.texture(s, format, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)?,
                    self.texture(s, format, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)?,
                ],
                depth,
                vectors,
            });
            self.anew = true;
        }
        self.swap_chain(size, format)?;
        // The set this frame fills must have been shown: if the frames
        // waiting are that far behind, show the oldest at once.
        while let Some(head) = self.shows.front().filter(|_| self.shows.iter().any(|s| s.set == self.set)) {
            let made = head.made;
            self.wait(made);
            self.hurry = true;
            let shown = self.advance();
            self.hurry = false;
            shown?;
        }
        // Generation needs the inputs, the camera and a frame before.
        let genp = m.params.filter(|p| p.axes.is_some() && m.layout.depth.is_some());
        if let Some(p) = genp {
            let flags = crate::fsrfg::flags(p.depth_inverted, p.vectors_jittered, p.vectors_at_output, format);
            let fits = self.context.as_ref().is_some_and(|(_, f, r, s, fm)| {
                *f == flags && r[0] >= p.render[0] && r[1] >= p.render[1] && *s == size && *fm == format
            });
            if !fits {
                self.idle();
                self.context = None;
                match crate::fsrfg::Context::make_on(Some(&self.device), size, format, p.render, flags) {
                    Ok(c) => {
                        tracing::info!(
                            provider = %c.provider,
                            memory_mib = c.memory >> 20,
                            card = %self.name,
                            "second-card frame generation: FSR frame generation context made"
                        );
                        self.context = Some((c, flags, p.render, size, format));
                    }
                    Err(why) => return Err(format!("FSR frame generation on the second card: {why}")),
                }
                self.anew = true;
            }
        }
        let reset = self.anew || genp.is_none_or(|p| p.reset);
        let i = self.list()?;
        let list = self.lists[i].list.clone();
        let buffer = self.opened[m.slot].clone();
        let set = self.set;
        let t = self.textures.as_ref().ok_or("no textures")?;
        let (picture, hudless, generated) = (t.picture[set].clone(), t.hudless.clone(), t.generated[set].clone());
        let (depth, vectors) = (t.depth.clone(), t.vectors.clone());
        let mut failure = None;
        let mut generated_ok = false;
        // SAFETY: an open list of ours; our textures in their states of rest,
        // the slot's buffer written behind the fence the queue waits for.
        unsafe {
            let mut targets = vec![picture.clone()];
            if m.ui {
                targets.push(hudless.clone());
            }
            let inputs = genp.is_some();
            if inputs {
                if let (Some(d), Some(v)) = (&depth, &vectors) {
                    targets.push(d.clone());
                    targets.push(v.clone());
                }
            }
            let to_dest: Vec<_> = targets.iter().map(|r| transition(r, REST, D3D12_RESOURCE_STATE_COPY_DEST)).collect();
            list.ResourceBarrier(&to_dest);
            from_buffer(&list, &picture, &buffer, m.layout.picture, format);
            if m.ui {
                from_buffer(&list, &hudless, &buffer, m.layout.hudless, format);
            }
            if inputs {
                if let (Some(d), Some(v), Some((dfp, df)), Some((vfp, vf))) = (&depth, &vectors, m.layout.depth, m.layout.vectors) {
                    from_buffer(&list, d, &buffer, dfp, df);
                    from_buffer(&list, v, &buffer, vfp, vf);
                }
            }
            let back: Vec<_> = targets.iter().map(|r| transition(r, D3D12_RESOURCE_STATE_COPY_DEST, REST)).collect();
            list.ResourceBarrier(&back);
            if let (Some(p), Some((context, ..)), Some(d), Some(v)) = (genp, self.context.as_ref(), &depth, &vectors) {
                let [right, up, forward, position] = p.axes.unwrap_or_default();
                list.ResourceBarrier(&[transition(&generated, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                let swap_chain = self.swap.as_ref().map_or(std::ptr::null_mut(), |s| s.0.as_raw());
                let frame = crate::fsrfg::Frame {
                    swap_chain,
                    depth: d,
                    vectors: v,
                    picture: &picture,
                    output: &generated,
                    hudless: m.ui.then_some(&hudless),
                    size,
                    format,
                    render: p.render,
                    jitter: p.jitter,
                    vectors_scale: p.vectors_scale,
                    planes: p.planes,
                    fov: p.fov,
                    frame_ms: self.interval.as_secs_f32() * 1000.0,
                    reset,
                    position,
                    up,
                    right,
                    forward,
                };
                failure = context.generate(&list, &frame).err();
                list.ResourceBarrier(&[transition(&generated, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                generated_ok = failure.is_none() && !reset;
            }
            // The slot is read once the render card's copy into it has run,
            // and this set written once the present queue has done with it.
            self.queue.Wait(&self.cross, m.value).map_err(|e| format!("queue wait ({e})"))?;
            self.queue.Wait(&self.pfence, self.set_free[set]).map_err(|e| format!("queue wait ({e})"))?;
        }
        self.execute(i)?;
        let made = self.value;
        // SAFETY: the second card's fence, behind the list that read the slot.
        unsafe { self.queue.Signal(&self.shared.release, m.value) }.map_err(|e| format!("release ({e})"))?;
        if let Some(why) = failure {
            FAILED.fetch_add(1, Relaxed);
            self.failures += 1;
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::error!("second-card frame generation: {why} (said once; counted)");
            }
            if self.failures >= 8 {
                return Err(format!("8 generations failed in a row, the last: {why}"));
            }
            self.anew = true;
        } else if genp.is_some() {
            self.failures = 0;
            self.anew = false;
        } else {
            SKIPPED.fetch_add(1, Relaxed);
            self.anew = true;
        }
        self.shows.push_back(Show {
            made,
            set,
            generated: generated_ok,
            gen_shown: false,
            real_ready: false,
            due: None,
            asked: Instant::now(),
            cross_value: m.value,
            crossed: None,
        });
        self.set = (self.set + 1) % SETS;
        Ok(())
    }
}

/// The render card's LUID and name.
pub(crate) fn luid_and_name(adapter: Option<&IDXGIAdapter3>) -> (windows::Win32::Foundation::LUID, String) {
    adapter
        // SAFETY: a plain query.
        .and_then(|a| unsafe { a.GetDesc1() }.ok())
        .map(|d| (d.AdapterLuid, name_of(&d)))
        .unwrap_or_default()
}


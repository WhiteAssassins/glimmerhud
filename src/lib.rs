//! glimmerhud: Vulkan layer that draws a discreet one-line frame-time HUD.
//!
//! It sits between the game (or DXVK / VKD3D-Proton) and the driver, measures the
//! time between presents and draws `FPS · ms · …` into the image just before it is shown.

/// Writes a line to stderr, ignoring errors: `eprintln!` panics on a closed or broken
/// stderr, and with `panic = "abort"` that would kill the game.
macro_rules! warn {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod config;
mod handoff;
mod hotkey;
mod overlay;
mod registry;
mod sensors;
mod stats;
mod sync;

use ash::vk;
use ash::vk::Handle;
use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};

use registry::Registry;
use sync::Arc;

use overlay::Overlay;
use stats::FrameStats;

const LOADER_INSTANCE_CREATE_INFO: i32 = 47;
const LOADER_DEVICE_CREATE_INFO: i32 = 48;
const LAYER_LINK_INFO: i32 = 0;
const LOADER_DATA_CALLBACK: i32 = 1;

/// Registers a dispatchable object created inside the layer (our command buffers) with the loader.
type SetDeviceLoaderData = unsafe extern "system" fn(vk::Device, *mut c_void) -> vk::Result;

#[repr(C)]
struct LayerInstanceLink {
    next: *mut LayerInstanceLink,
    next_gipa: vk::PFN_vkGetInstanceProcAddr,
    next_gpdpa: *const c_void,
}

#[repr(C)]
struct LayerInstanceCreateInfo {
    s_type: vk::StructureType,
    p_next: *const c_void,
    function: i32,
    layer_info: *mut LayerInstanceLink,
}

#[repr(C)]
struct LayerDeviceLink {
    next: *mut LayerDeviceLink,
    next_gipa: vk::PFN_vkGetInstanceProcAddr,
    next_gdpa: vk::PFN_vkGetDeviceProcAddr,
}

#[repr(C)]
struct LayerDeviceCreateInfo {
    s_type: vk::StructureType,
    p_next: *const c_void,
    function: i32,
    layer_info: *mut LayerDeviceLink,
}

unsafe fn find_link<T>(mut p: *const c_void, s_type: i32, function: i32) -> *mut T {
    #[repr(C)]
    struct Header {
        s_type: vk::StructureType,
        p_next: *const c_void,
        function: i32,
    }
    while !p.is_null() {
        let h = unsafe { &*(p as *const Header) };
        if h.s_type.as_raw() == s_type && h.function == function {
            return p as *mut T;
        }
        p = h.p_next;
    }
    std::ptr::null_mut()
}

/// Dispatchable handles start with the loader's dispatch-table pointer; queues share
/// their device's, so it identifies a device from any of its queues.
unsafe fn key<H: Handle>(h: H) -> usize {
    unsafe { *(h.as_raw() as *const usize) }
}

struct InstanceData {
    key: usize,
    next_gipa: vk::PFN_vkGetInstanceProcAddr,
    instance: ash::Instance,
}

struct Swapchain {
    handle: u64,
    format: vk::Format,
    color_space: vk::ColorSpaceKHR,
    extent: vk::Extent2D,
    overlay: Option<Overlay>,
    /// Never draw on this swapchain (unsupported mode, or something failed once).
    failed: bool,
    stats: FrameStats,
}

#[derive(Default)]
struct DeviceState {
    queue_families: Vec<(u64, u32)>,
    swapchains: Vec<Swapchain>,
    cache: overlay::Cache,
}

/// Immutable per-device data plus the mutable part behind its own lock, so a slow
/// device never blocks lookups or other devices.
struct Device {
    key: usize,
    /// sysfs path and PCI id of this device's GPU for the sensors; `(None, 0)` if not AMD.
    gpu: (Option<std::path::PathBuf>, u32),
    next_gdpa: vk::PFN_vkGetDeviceProcAddr,
    device: ash::Device,
    set_loader_data: Option<SetDeviceLoaderData>,
    swapchain_fn: Option<ash::khr::swapchain::DeviceFn>,
    get_device_queue2: Option<vk::PFN_vkGetDeviceQueue2>,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    graphics_families: Vec<bool>,
    state: Mutex<DeviceState>,
}

static INSTANCES: RwLock<Vec<InstanceData>> = RwLock::new(Vec::new());
/// Physical device handle -> key of the instance it belongs to.
static PHYSICAL_DEVICES: Mutex<Vec<(u64, usize)>> = Mutex::new(Vec::new());
static DEVICES: LazyLock<Registry<Device>> = LazyLock::new(Registry::new);
/// Key of the device whose GPU the sensors report: the last one that presented.
static SENSOR_DEVICE: AtomicUsize = AtomicUsize::new(0);

/// Processes that create Vulkan devices but aren't the game: launchers, web helpers,
/// compositors (`glimmerhud gamescope -- %command%` would draw the HUD twice).
const BLACKLIST: &[&str] = &[
    "battle.net.exe",
    "bethesdanetlauncher.exe",
    "bethesdanetupdater.exe",
    "eadesktop.exe",
    "epicgameslauncher.exe",
    "explorer.exe",
    "galaxyclient.exe",
    "gamescope",
    "igoproxy.exe",
    "igoproxy64.exe",
    "monado-service",
    "origin.exe",
    "originthinsetup.exe",
    "qtwebengineprocess",
    "qtwebengineprocess.exe",
    "rundll32.exe",
    "steam",
    "steam.exe",
    "steamwebhelper",
    "steamwebhelper.exe",
    "upc.exe",
    "uplaywebcore.exe",
    "vrcompositor",
];

/// The HUD stays off in blacklisted processes (all hooks just forward).
static DISABLED: LazyLock<bool> = LazyLock::new(|| {
    std::fs::read("/proc/self/cmdline")
        .ok()
        .and_then(|c| process_name(&c))
        .is_some_and(|n| BLACKLIST.contains(&n.as_str()))
});

/// Lower-case executable name from `/proc/self/cmdline`; for Wine the Windows program
/// it runs (`wine64-preloader C:\Game\Launcher.exe` -> `launcher.exe`).
fn process_name(cmdline: &[u8]) -> Option<String> {
    let base = |arg: &[u8]| {
        let s = String::from_utf8_lossy(arg);
        s.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase()
    };
    let mut args = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty());
    let first = base(args.next()?);
    let wine = ["wine", "wine64", "wine-preloader", "wine64-preloader"];
    if wine.contains(&first.as_str()) {
        args.next().map(base)
    } else {
        Some(first)
    }
}

fn find_device(k: usize) -> Option<Arc<Device>> {
    DEVICES.get(k)
}

fn instance_gipa(k: usize) -> Option<vk::PFN_vkGetInstanceProcAddr> {
    INSTANCES
        .read()
        .unwrap()
        .iter()
        .find(|i| i.key == k)
        .map(|i| i.next_gipa)
}

fn record_physical_devices(instance_key: usize, pds: &[vk::PhysicalDevice]) {
    let mut map = PHYSICAL_DEVICES.lock().unwrap();
    for pd in pds {
        if !map.iter().any(|(h, _)| *h == pd.as_raw()) {
            map.push((pd.as_raw(), instance_key));
        }
    }
}

/// What `present_overlay` drew, for the real present.
struct Drawn {
    semaphore: vk::Semaphore,
    swapchain: u64,
    /// The image band the HUD touched (added to the app's damage rectangles).
    area: vk::Rect2D,
}

impl Device {
    /// Counts the frame and draws the HUD for a single-swapchain present.
    unsafe fn present_overlay(
        &self,
        st: &mut DeviceState,
        queue: vk::Queue,
        info: &vk::PresentInfoKHR<'_>,
    ) -> Option<Drawn> {
        if *DISABLED {
            return None;
        }
        // The sensors follow the GPU that presents, not the last device created
        // (engines often create a device on every adapter, or on the iGPU last).
        if SENSOR_DEVICE.load(Ordering::Relaxed) != self.key {
            SENSOR_DEVICE.store(self.key, Ordering::Relaxed);
            sensors::set_gpu(self.gpu.0.clone(), self.gpu.1);
        }
        sensors::start();
        let DeviceState {
            queue_families,
            swapchains: chains,
            cache,
        } = st;
        let swapchains =
            unsafe { std::slice::from_raw_parts(info.p_swapchains, info.swapchain_count as usize) };
        for s in swapchains {
            if let Some(sc) = chains.iter_mut().find(|sc| sc.handle == s.as_raw()) {
                sc.stats.on_present();
            }
        }
        if swapchains.len() != 1 || !sensors::visible() {
            return None;
        }
        let family = queue_families.iter().find(|(q, _)| *q == queue.as_raw())?.1;
        if !self
            .graphics_families
            .get(family as usize)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }
        let image_index = unsafe { *info.p_image_indices };
        let sc = chains
            .iter_mut()
            .find(|sc| sc.handle == swapchains[0].as_raw())?;
        if sc.failed {
            return None;
        }
        if sc.overlay.is_none() {
            let set_loader_data = self.set_loader_data?;
            let sfn = self.swapchain_fn.as_ref()?;
            let created = unsafe {
                swapchain_images(&self.device, sfn, swapchains[0]).and_then(|images| {
                    Overlay::new(
                        &self.device,
                        cache,
                        set_loader_data,
                        &self.mem_props,
                        family,
                        queue,
                        sc.format,
                        sc.color_space,
                        sc.extent,
                        &images,
                    )
                })
            };
            match created {
                Ok(o) => sc.overlay = Some(o),
                Err(e) => {
                    warn!("glimmerhud: can't create the overlay ({e:?}); HUD off for this window");
                    sc.failed = true;
                    return None;
                }
            }
        }
        let overlay = sc.overlay.as_mut()?;
        if overlay.family != family {
            return None;
        }
        let wait = if info.wait_semaphore_count == 0 {
            &[][..]
        } else {
            unsafe {
                std::slice::from_raw_parts(
                    info.p_wait_semaphores,
                    info.wait_semaphore_count as usize,
                )
            }
        };
        match unsafe {
            overlay.draw(
                &self.device,
                queue,
                image_index,
                wait,
                sc.stats.hud_text(),
                sc.stats.generation(),
            )
        } {
            Ok(semaphore) => Some(Drawn {
                semaphore,
                swapchain: sc.handle,
                area: overlay.text_area(),
            }),
            Err(e) => {
                // Once, not every frame: the HUD stays off on this swapchain.
                warn!("glimmerhud: drawing failed ({e:?}); HUD off for this window");
                sc.failed = true;
                None
            }
        }
    }
}

unsafe fn swapchain_images(
    dev: &ash::Device,
    sfn: &ash::khr::swapchain::DeviceFn,
    swapchain: vk::SwapchainKHR,
) -> Result<Vec<vk::Image>, vk::Result> {
    unsafe {
        let mut count = 0;
        (sfn.get_swapchain_images_khr)(dev.handle(), swapchain, &mut count, std::ptr::null_mut())
            .result()?;
        let mut images = vec![vk::Image::null(); count as usize];
        (sfn.get_swapchain_images_khr)(dev.handle(), swapchain, &mut count, images.as_mut_ptr())
            .result()?;
        images.truncate(count as usize);
        Ok(images)
    }
}

macro_rules! void_fn {
    ($f:expr, $ty:ty) => {
        Some(unsafe { std::mem::transmute::<$ty, unsafe extern "system" fn()>($f as $ty) })
    };
}

unsafe fn cast<T>(f: vk::PFN_vkVoidFunction) -> Option<T> {
    f.map(|f| unsafe { std::mem::transmute_copy::<unsafe extern "system" fn(), T>(&f) })
}

fn as_loader(f: vk::PFN_vkVoidFunction) -> *const c_void {
    f.map_or(std::ptr::null(), |f| f as *const c_void)
}

unsafe extern "system" fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Instance,
) -> vk::Result {
    unsafe {
        let link: *mut LayerInstanceCreateInfo =
            find_link((*info).p_next, LOADER_INSTANCE_CREATE_INFO, LAYER_LINK_INFO);
        if link.is_null() || (*link).layer_info.is_null() {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        let next_gipa = (*(*link).layer_info).next_gipa;
        (*link).layer_info = (*(*link).layer_info).next;

        let Some(next_create) = cast::<vk::PFN_vkCreateInstance>(next_gipa(
            vk::Instance::null(),
            c"vkCreateInstance".as_ptr(),
        )) else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let r = next_create(info, alloc, out);
        if r != vk::Result::SUCCESS {
            return r;
        }
        let handle = *out;
        let instance =
            ash::Instance::load_with(|n| as_loader(next_gipa(handle, n.as_ptr())), handle);
        if let Ok(pds) = instance.enumerate_physical_devices() {
            record_physical_devices(key(handle), &pds);
        }
        INSTANCES.write().unwrap().push(InstanceData {
            key: key(handle),
            next_gipa,
            instance,
        });
        r
    }
}

unsafe extern "system" fn destroy_instance(
    instance: vk::Instance,
    alloc: *const vk::AllocationCallbacks<'_>,
) {
    unsafe {
        let k = key(instance);
        let data = {
            let mut instances = INSTANCES.write().unwrap();
            instances
                .iter()
                .position(|i| i.key == k)
                .map(|i| instances.swap_remove(i))
        };
        PHYSICAL_DEVICES.lock().unwrap().retain(|(_, v)| *v != k);
        if let Some(d) = data {
            (d.instance.fp_v1_0().destroy_instance)(instance, alloc);
        }
    }
}

unsafe extern "system" fn enumerate_physical_devices(
    instance: vk::Instance,
    count: *mut u32,
    out: *mut vk::PhysicalDevice,
) -> vk::Result {
    unsafe {
        let k = key(instance);
        let next = INSTANCES
            .read()
            .unwrap()
            .iter()
            .find(|i| i.key == k)
            .map(|i| i.instance.fp_v1_0().enumerate_physical_devices);
        let Some(next) = next else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let r = next(instance, count, out);
        if !out.is_null() && (r == vk::Result::SUCCESS || r == vk::Result::INCOMPLETE) {
            record_physical_devices(k, std::slice::from_raw_parts(out, *count as usize));
        }
        r
    }
}

/// sysfs directory of the GPU, from VK_EXT_pci_bus_info when the driver offers it.
unsafe fn gpu_sysfs_path(
    inst: &InstanceData,
    pd: vk::PhysicalDevice,
) -> Option<std::path::PathBuf> {
    unsafe {
        let has_ext = inst
            .instance
            .enumerate_device_extension_properties(pd)
            .ok()?
            .iter()
            .any(|e| e.extension_name_as_c_str() == Ok(c"VK_EXT_pci_bus_info"));
        if !has_ext {
            return None;
        }
        let handle = inst.instance.handle();
        let props2_fn = cast::<vk::PFN_vkGetPhysicalDeviceProperties2>((inst.next_gipa)(
            handle,
            c"vkGetPhysicalDeviceProperties2".as_ptr(),
        ))
        .or_else(|| {
            cast::<vk::PFN_vkGetPhysicalDeviceProperties2>((inst.next_gipa)(
                handle,
                c"vkGetPhysicalDeviceProperties2KHR".as_ptr(),
            ))
        })?;
        let mut pci = vk::PhysicalDevicePCIBusInfoPropertiesEXT::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut pci);
        props2_fn(pd, &mut p2);
        Some(
            format!(
                "/sys/bus/pci/devices/{:04x}:{:02x}:{:02x}.{:x}",
                pci.pci_domain, pci.pci_bus, pci.pci_device, pci.pci_function
            )
            .into(),
        )
    }
}

unsafe extern "system" fn create_device(
    physical_device: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Device,
) -> vk::Result {
    unsafe {
        let link: *mut LayerDeviceCreateInfo =
            find_link((*info).p_next, LOADER_DEVICE_CREATE_INFO, LAYER_LINK_INFO);
        let callback: *mut LayerDeviceCreateInfo = find_link(
            (*info).p_next,
            LOADER_DEVICE_CREATE_INFO,
            LOADER_DATA_CALLBACK,
        );
        if link.is_null() || (*link).layer_info.is_null() {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        // Same union slot as `layer_info`, holding pfnSetDeviceLoaderData for this entry.
        let set_loader_data =
            (!callback.is_null() && !(*callback).layer_info.is_null()).then(|| {
                std::mem::transmute::<*mut LayerDeviceLink, SetDeviceLoaderData>(
                    (*callback).layer_info,
                )
            });
        let next_gipa = (*(*link).layer_info).next_gipa;
        let next_gdpa = (*(*link).layer_info).next_gdpa;
        (*link).layer_info = (*(*link).layer_info).next;

        let instance_key = PHYSICAL_DEVICES
            .lock()
            .unwrap()
            .iter()
            .find(|(h, _)| *h == physical_device.as_raw())
            .map(|p| p.1);
        let instance_handle = instance_key
            .and_then(|k| {
                INSTANCES
                    .read()
                    .unwrap()
                    .iter()
                    .find(|i| i.key == k)
                    .map(|i| i.instance.handle())
            })
            .unwrap_or(vk::Instance::null());
        // Ask with the real instance first: a layer below may not answer a null one.
        let lookup = |instance| {
            cast::<vk::PFN_vkCreateDevice>(next_gipa(instance, c"vkCreateDevice".as_ptr()))
        };
        let Some(next_create) = lookup(instance_handle).or_else(|| lookup(vk::Instance::null()))
        else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let r = next_create(physical_device, info, alloc, out);
        if r != vk::Result::SUCCESS {
            return r;
        }
        let dev = *out;
        let device = ash::Device::load_with(|n| as_loader(next_gdpa(dev, n.as_ptr())), dev);
        let swapchain_fn = next_gdpa(dev, c"vkQueuePresentKHR".as_ptr()).map(|_| {
            ash::khr::swapchain::DeviceFn::load(|n| as_loader(next_gdpa(dev, n.as_ptr())))
        });
        let get_device_queue2 = cast(next_gdpa(dev, c"vkGetDeviceQueue2".as_ptr()));

        let mut gpu = (None, 0);
        let mut mem_props = vk::PhysicalDeviceMemoryProperties::default();
        let mut graphics_families = Vec::new();
        {
            let instances = INSTANCES.read().unwrap();
            match instance_key.and_then(|k| instances.iter().find(|i| i.key == k)) {
                Some(inst) => {
                    let props = inst
                        .instance
                        .get_physical_device_properties(physical_device);
                    if props.vendor_id == 0x1002 && !*DISABLED {
                        gpu = (gpu_sysfs_path(inst, physical_device), props.device_id);
                    }
                    mem_props = inst
                        .instance
                        .get_physical_device_memory_properties(physical_device);
                    graphics_families = inst
                        .instance
                        .get_physical_device_queue_family_properties(physical_device)
                        .iter()
                        .map(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                        .collect();
                }
                None => warn!("glimmerhud: unknown GPU for the layer; HUD off on this device"),
            }
        }

        let data = Device {
            key: key(dev),
            gpu,
            next_gdpa,
            device,
            set_loader_data,
            swapchain_fn,
            get_device_queue2,
            mem_props,
            graphics_families,
            state: Mutex::new(DeviceState::default()),
        };
        DEVICES.insert(key(dev), data);
        r
    }
}

unsafe extern "system" fn destroy_device(
    device: vk::Device,
    alloc: *const vk::AllocationCallbacks<'_>,
) {
    unsafe {
        if let Some(d) = DEVICES.remove(key(device)) {
            {
                let mut st = d.state.lock().unwrap();
                let st = &mut *st;
                for mut sc in st.swapchains.drain(..) {
                    if let Some(mut o) = sc.overlay.take()
                        && !o.destroy(&d.device)
                    {
                        st.cache.leak();
                    }
                }
                st.cache.destroy(&d.device);
            }
            // The game may exit right after: get the last frame times on disk.
            stats::flush_log();
            (d.device.fp_v1_0().destroy_device)(device, alloc);
        }
    }
}

fn remember_queue(d: &Device, queue: vk::Queue, family: u32) {
    if queue.is_null() {
        return;
    }
    let mut st = d.state.lock().unwrap();
    if let Some(e) = st
        .queue_families
        .iter_mut()
        .find(|(q, _)| *q == queue.as_raw())
    {
        e.1 = family;
    } else {
        st.queue_families.push((queue.as_raw(), family));
    }
}

unsafe extern "system" fn get_device_queue(
    device: vk::Device,
    family: u32,
    index: u32,
    out: *mut vk::Queue,
) {
    unsafe {
        let Some(d) = find_device(key(device)) else {
            return;
        };
        (d.device.fp_v1_0().get_device_queue)(device, family, index, out);
        remember_queue(&d, *out, family);
    }
}

unsafe extern "system" fn get_device_queue2(
    device: vk::Device,
    info: *const vk::DeviceQueueInfo2<'_>,
    out: *mut vk::Queue,
) {
    unsafe {
        let Some(d) = find_device(key(device)) else {
            return;
        };
        let Some(next) = d.get_device_queue2 else {
            return;
        };
        next(device, info, out);
        remember_queue(&d, *out, (*info).queue_family_index);
    }
}

unsafe extern "system" fn create_swapchain(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SwapchainKHR,
) -> vk::Result {
    unsafe {
        let Some(d) = find_device(key(device)) else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let Some(next) = d.swapchain_fn.as_ref().map(|s| s.create_swapchain_khr) else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let ci = *info;
        // Protected images and shared-presentable modes can't use our per-image model.
        let unsupported = ci.flags.contains(vk::SwapchainCreateFlagsKHR::PROTECTED)
            || ci.present_mode == vk::PresentModeKHR::SHARED_DEMAND_REFRESH
            || ci.present_mode == vk::PresentModeKHR::SHARED_CONTINUOUS_REFRESH;
        let mut ours = ci;
        if !unsupported {
            // We render into the images, so they must be usable as color attachments
            // (every surface supports this usage, the spec guarantees it).
            ours.image_usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
            // Views of every image are made up front, which needs memory bound to all of
            // them; allocating it at creation is always a valid way to honor the flag.
            ours.flags &= !vk::SwapchainCreateFlagsKHR::DEFERRED_MEMORY_ALLOCATION_EXT;
        }
        let mut r = next(device, &ours, alloc, out);
        let mut failed = unsupported;
        if r != vk::Result::SUCCESS
            && (ours.image_usage != ci.image_usage || ours.flags != ci.flags)
        {
            // A driver refused the extra usage anyway: create exactly what the game asked
            // for, without the HUD. The failed call already retired oldSwapchain, and a
            // retired swapchain must not be passed again.
            let plain = vk::SwapchainCreateInfoKHR {
                old_swapchain: vk::SwapchainKHR::null(),
                ..ci
            };
            r = next(device, &plain, alloc, out);
            failed = true;
        }
        if r == vk::Result::SUCCESS {
            let mut st = d.state.lock().unwrap();
            // A recreated swapchain (resize, alt-tab) keeps the old one's numbers, so the
            // HUD neither blanks nor restarts its window.
            let stats = st
                .swapchains
                .iter_mut()
                .find(|s| s.handle == ci.old_swapchain.as_raw() && !ci.old_swapchain.is_null())
                .map(|s| std::mem::replace(&mut s.stats, FrameStats::new()))
                .unwrap_or_else(FrameStats::new);
            st.swapchains.push(Swapchain {
                handle: (*out).as_raw(),
                format: ci.image_format,
                color_space: ci.image_color_space,
                extent: ci.image_extent,
                overlay: None,
                failed,
                stats,
            });
        }
        r
    }
}

unsafe extern "system" fn destroy_swapchain(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    alloc: *const vk::AllocationCallbacks<'_>,
) {
    unsafe {
        let Some(d) = find_device(key(device)) else {
            return;
        };
        {
            let mut st = d.state.lock().unwrap();
            if let Some(i) = st
                .swapchains
                .iter()
                .position(|s| s.handle == swapchain.as_raw())
            {
                let sc = st.swapchains.swap_remove(i);
                if let Some(mut o) = sc.overlay
                    && !o.destroy(&d.device)
                {
                    st.cache.leak();
                }
            }
        }
        if let Some(next) = d.swapchain_fn.as_ref().map(|s| s.destroy_swapchain_khr) {
            next(device, swapchain, alloc);
        }
    }
}

unsafe extern "system" fn queue_present(
    queue: vk::Queue,
    info: *const vk::PresentInfoKHR<'_>,
) -> vk::Result {
    unsafe {
        let Some(d) = find_device(key(queue)) else {
            return vk::Result::ERROR_DEVICE_LOST;
        };
        let Some(present) = d.swapchain_fn.as_ref().map(|s| s.queue_present_khr) else {
            return vk::Result::ERROR_DEVICE_LOST;
        };
        let drawn = {
            let mut st = d.state.lock().unwrap();
            d.present_overlay(&mut st, queue, &*info)
        };
        let Some(drawn) = drawn else {
            return present(queue, info);
        };
        let swapchain = drawn.swapchain;
        // The HUD submit already waited on the game's semaphores; present waits on ours.
        let mut present_info = *info;
        present_info.wait_semaphore_count = 1;
        present_info.p_wait_semaphores = &drawn.semaphore;
        // Keep the HUD inside the damage the app reports (incremental present, e.g. Zink).
        let mut regions_storage = None;
        let mut rects = Vec::new();
        let mut region = vk::PresentRegionKHR::default();
        if let Some(app) = head_present_regions(present_info.p_next) {
            regions_storage = Some(with_hud_damage(app, drawn.area, &mut rects, &mut region));
        }
        if let Some(r) = regions_storage.as_ref() {
            present_info.p_next = (r as *const vk::PresentRegionsKHR<'_>).cast();
        }
        let r = present(queue, &present_info);
        if !matches!(
            r,
            vk::Result::SUCCESS | vk::Result::SUBOPTIMAL_KHR | vk::Result::ERROR_OUT_OF_DATE_KHR
        ) {
            // Our semaphore may not have been waited on: don't reuse it on this swapchain.
            if let Some(sc) = d
                .state
                .lock()
                .unwrap()
                .swapchains
                .iter_mut()
                .find(|s| s.handle == swapchain)
            {
                sc.failed = true;
            }
        }
        r
    }
}

/// The app's VkPresentRegionsKHR, if it is the first struct of the present's pNext
/// chain (the usual case; one further down is left alone, as the chain can't be copied).
unsafe fn head_present_regions<'a>(p_next: *const c_void) -> Option<&'a vk::PresentRegionsKHR<'a>> {
    let head = p_next as *const vk::BaseInStructure<'_>;
    if head.is_null() || unsafe { (*head).s_type } != vk::StructureType::PRESENT_REGIONS_KHR {
        return None;
    }
    Some(unsafe { &*(p_next as *const vk::PresentRegionsKHR<'_>) })
}

/// A copy of the app's (single-swapchain) present regions with the HUD band added.
/// An empty rectangle list already means "whole image" and is kept as it is.
unsafe fn with_hud_damage<'a>(
    app: &'a vk::PresentRegionsKHR<'a>,
    area: vk::Rect2D,
    rects: &'a mut Vec<vk::RectLayerKHR>,
    region: &'a mut vk::PresentRegionKHR<'a>,
) -> vk::PresentRegionsKHR<'a> {
    let mut out = vk::PresentRegionsKHR {
        p_next: app.p_next,
        swapchain_count: app.swapchain_count,
        p_regions: app.p_regions,
        ..Default::default()
    };
    if app.swapchain_count != 1 || app.p_regions.is_null() {
        return out;
    }
    let r = unsafe { *app.p_regions };
    if r.rectangle_count == 0 || r.p_rectangles.is_null() {
        return out;
    }
    rects.extend_from_slice(unsafe {
        std::slice::from_raw_parts(r.p_rectangles, r.rectangle_count as usize)
    });
    rects.push(vk::RectLayerKHR {
        offset: area.offset,
        extent: area.extent,
        layer: 0,
    });
    *region = vk::PresentRegionKHR {
        rectangle_count: rects.len() as u32,
        p_rectangles: rects.as_ptr(),
        ..Default::default()
    };
    out.p_regions = region;
    out
}

fn device_hook(name: &CStr) -> vk::PFN_vkVoidFunction {
    match name.to_bytes() {
        b"vkGetDeviceProcAddr" => {
            void_fn!(glimmerhud_GetDeviceProcAddr, vk::PFN_vkGetDeviceProcAddr)
        }
        b"vkDestroyDevice" => void_fn!(destroy_device, vk::PFN_vkDestroyDevice),
        b"vkGetDeviceQueue" => void_fn!(get_device_queue, vk::PFN_vkGetDeviceQueue),
        b"vkGetDeviceQueue2" => void_fn!(get_device_queue2, vk::PFN_vkGetDeviceQueue2),
        b"vkCreateSwapchainKHR" => void_fn!(create_swapchain, vk::PFN_vkCreateSwapchainKHR),
        b"vkDestroySwapchainKHR" => void_fn!(destroy_swapchain, vk::PFN_vkDestroySwapchainKHR),
        b"vkQueuePresentKHR" => void_fn!(queue_present, vk::PFN_vkQueuePresentKHR),
        _ => None,
    }
}

/// Layer entry point, called by the Vulkan loader.
///
/// # Safety
/// `name` must be a valid NUL-terminated string and `instance` null or a live
/// instance created through this layer, as the Vulkan spec requires of the caller.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn glimmerhud_GetInstanceProcAddr(
    instance: vk::Instance,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let n = unsafe { CStr::from_ptr(name) };
    match n.to_bytes() {
        b"vkGetInstanceProcAddr" => {
            return void_fn!(
                glimmerhud_GetInstanceProcAddr,
                vk::PFN_vkGetInstanceProcAddr
            );
        }
        b"vkCreateInstance" => return void_fn!(create_instance, vk::PFN_vkCreateInstance),
        _ => {}
    }
    if instance == vk::Instance::null() {
        // Layers above us look this up with a null instance (the loader docs' pattern,
        // used by MangoHud and Mesa's overlay); returning null would fail vkCreateDevice.
        return match n.to_bytes() {
            b"vkCreateDevice" => void_fn!(create_device, vk::PFN_vkCreateDevice),
            _ => None,
        };
    }
    let gipa = instance_gipa(unsafe { key(instance) })?;
    let forwarded = unsafe { gipa(instance, name) };
    let ours = match n.to_bytes() {
        b"vkDestroyInstance" => void_fn!(destroy_instance, vk::PFN_vkDestroyInstance),
        b"vkCreateDevice" => void_fn!(create_device, vk::PFN_vkCreateDevice),
        b"vkEnumeratePhysicalDevices" => void_fn!(
            enumerate_physical_devices,
            vk::PFN_vkEnumeratePhysicalDevices
        ),
        _ => device_hook(n),
    };
    // Only intercept what the layers/driver below actually provide.
    if forwarded.is_some() {
        ours.or(forwarded)
    } else {
        None
    }
}

/// Layer entry point, called by the Vulkan loader.
///
/// # Safety
/// `name` must be a valid NUL-terminated string and `device` a live device
/// created through this layer, as the Vulkan spec requires of the caller.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn glimmerhud_GetDeviceProcAddr(
    device: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let n = unsafe { CStr::from_ptr(name) };
    let next = find_device(unsafe { key(device) }).map(|d| d.next_gdpa);
    let forwarded = next.and_then(|gdpa| unsafe { gdpa(device, name) });
    // Only intercept what the driver below actually provides (e.g. no swapchain → no present hook).
    match device_hook(n) {
        Some(f) if forwarded.is_some() || n.to_bytes() == b"vkGetDeviceProcAddr" => Some(f),
        _ => forwarded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static CREATE_CALLS: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
    static LAST_FLAGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static ACCEPT_COLOR_ATTACHMENT: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(true);

    unsafe extern "system" fn fake_create_swapchain(
        _: vk::Device,
        info: *const vk::SwapchainCreateInfoKHR<'_>,
        _: *const vk::AllocationCallbacks<'_>,
        out: *mut vk::SwapchainKHR,
    ) -> vk::Result {
        let info = unsafe { &*info };
        LAST_FLAGS.store(info.flags.as_raw(), std::sync::atomic::Ordering::Relaxed);
        CREATE_CALLS
            .lock()
            .unwrap()
            .push((info.image_usage.as_raw(), info.old_swapchain.as_raw()));
        let refused = info
            .image_usage
            .contains(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            && !ACCEPT_COLOR_ATTACHMENT.load(std::sync::atomic::Ordering::Relaxed);
        if refused {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        let n = CREATE_CALLS.lock().unwrap().len() as u64;
        unsafe { *out = vk::SwapchainKHR::from_raw(0x5C00 + n) };
        vk::Result::SUCCESS
    }

    /// The swapchain gets COLOR_ATTACHMENT for the HUD; if the driver refuses it, the
    /// game's own request is retried (without the retired oldSwapchain) and the HUD is
    /// disabled on that swapchain.
    #[test]
    #[cfg_attr(miri, ignore = "Miri gives each function-pointer cast its own address")]
    fn swapchain_usage_fallback() {
        let table: &'static [usize; 1] = Box::leak(Box::new([0x5CA1]));
        let device = vk::Device::from_raw(table.as_ptr() as u64);
        let mut d = fake_device();
        d.swapchain_fn = Some(ash::khr::swapchain::DeviceFn::load(|name| {
            if name == c"vkCreateSwapchainKHR" {
                fake_create_swapchain as *const c_void
            } else {
                std::ptr::null()
            }
        }));
        DEVICES.insert(0x5CA1, d);
        let deferred = vk::SwapchainCreateFlagsKHR::DEFERRED_MEMORY_ALLOCATION_EXT;
        let ci = vk::SwapchainCreateInfoKHR {
            flags: deferred,
            image_usage: vk::ImageUsageFlags::TRANSFER_DST,
            old_swapchain: vk::SwapchainKHR::from_raw(0x01D),
            ..Default::default()
        };
        let create = |out: &mut vk::SwapchainKHR| unsafe {
            create_swapchain(device, &ci, std::ptr::null(), out)
        };
        let both =
            (vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT).as_raw();

        let mut out = vk::SwapchainKHR::null();
        assert_eq!(create(&mut out), vk::Result::SUCCESS);
        assert_eq!(*CREATE_CALLS.lock().unwrap(), [(both, 0x01D)]);
        assert_eq!(
            LAST_FLAGS.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "deferred allocation is dropped for the HUD"
        );

        ACCEPT_COLOR_ATTACHMENT.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut refused = vk::SwapchainKHR::null();
        assert_eq!(create(&mut refused), vk::Result::SUCCESS);
        assert_eq!(
            CREATE_CALLS.lock().unwrap()[1..],
            [
                (both, 0x01D),
                (vk::ImageUsageFlags::TRANSFER_DST.as_raw(), 0)
            ]
        );
        assert_eq!(
            LAST_FLAGS.load(std::sync::atomic::Ordering::Relaxed),
            deferred.as_raw(),
            "the plain retry is exactly the game's request"
        );

        // Recreating from `out` carries its statistics over.
        find_device(0x5CA1)
            .unwrap()
            .state
            .lock()
            .unwrap()
            .swapchains[0]
            .stats
            .set_text_for_test("60 fps");
        let ci2 = vk::SwapchainCreateInfoKHR {
            old_swapchain: out,
            ..ci
        };
        let mut recreated = vk::SwapchainKHR::null();
        assert_eq!(
            unsafe { create_swapchain(device, &ci2, std::ptr::null(), &mut recreated) },
            vk::Result::SUCCESS
        );

        let d = DEVICES.remove(0x5CA1).unwrap();
        let st = d.state.lock().unwrap();
        let failed: Vec<(u64, bool)> = st.swapchains.iter().map(|s| (s.handle, s.failed)).collect();
        assert_eq!(
            failed,
            [
                (out.as_raw(), false),
                (refused.as_raw(), true),
                (recreated.as_raw(), true)
            ]
        );
        let texts: Vec<&str> = st.swapchains.iter().map(|s| s.stats.hud_text()).collect();
        assert_eq!(texts, ["", "", "60 fps"]);
    }

    unsafe extern "system" fn gipa_a(_: vk::Instance, _: *const c_char) -> vk::PFN_vkVoidFunction {
        None
    }
    unsafe extern "system" fn gipa_b(_: vk::Instance, _: *const c_char) -> vk::PFN_vkVoidFunction {
        None
    }
    unsafe extern "system" fn gdpa_none(_: vk::Device, _: *const c_char) -> vk::PFN_vkVoidFunction {
        None
    }

    fn fake_device() -> Device {
        Device {
            key: 0,
            gpu: (None, 0),
            next_gdpa: gdpa_none,
            device: unsafe { ash::Device::load_with(|_| std::ptr::null(), vk::Device::null()) },
            set_loader_data: None,
            swapchain_fn: None,
            get_device_queue2: None,
            mem_props: Default::default(),
            graphics_families: Vec::new(),
            state: Mutex::new(DeviceState::default()),
        }
    }

    fn addr(f: vk::PFN_vkVoidFunction) -> Option<usize> {
        f.map(|f| f as usize)
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri gives each function-pointer cast its own address")]
    fn device_hooks_route_to_our_functions() {
        let cases = [
            (
                c"vkGetDeviceProcAddr",
                void_fn!(glimmerhud_GetDeviceProcAddr, vk::PFN_vkGetDeviceProcAddr),
            ),
            (
                c"vkDestroyDevice",
                void_fn!(destroy_device, vk::PFN_vkDestroyDevice),
            ),
            (
                c"vkGetDeviceQueue",
                void_fn!(get_device_queue, vk::PFN_vkGetDeviceQueue),
            ),
            (
                c"vkGetDeviceQueue2",
                void_fn!(get_device_queue2, vk::PFN_vkGetDeviceQueue2),
            ),
            (
                c"vkCreateSwapchainKHR",
                void_fn!(create_swapchain, vk::PFN_vkCreateSwapchainKHR),
            ),
            (
                c"vkDestroySwapchainKHR",
                void_fn!(destroy_swapchain, vk::PFN_vkDestroySwapchainKHR),
            ),
            (
                c"vkQueuePresentKHR",
                void_fn!(queue_present, vk::PFN_vkQueuePresentKHR),
            ),
        ];
        for (name, expected) in cases {
            assert_eq!(addr(device_hook(name)), addr(expected), "{name:?}");
        }
        assert_eq!(addr(device_hook(c"vkCmdDraw")), None);
    }

    #[test]
    fn as_loader_keeps_pointer() {
        assert!(as_loader(None).is_null());
        let f = void_fn!(destroy_device, vk::PFN_vkDestroyDevice);
        assert_eq!(as_loader(f) as usize, addr(f).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri gives each function-pointer cast its own address")]
    fn instance_lookup_by_key() {
        let fake = |key, next_gipa| InstanceData {
            key,
            next_gipa,
            instance: unsafe {
                ash::Instance::load_with(|_| std::ptr::null(), vk::Instance::null())
            },
        };
        INSTANCES.write().unwrap().push(fake(0xA1, gipa_a));
        INSTANCES.write().unwrap().push(fake(0xB2, gipa_b));
        assert_eq!(
            instance_gipa(0xB2).map(|f| f as usize),
            Some(gipa_b as vk::PFN_vkGetInstanceProcAddr as usize)
        );
        assert_eq!(
            instance_gipa(0xA1).map(|f| f as usize),
            Some(gipa_a as vk::PFN_vkGetInstanceProcAddr as usize)
        );
        assert!(instance_gipa(0xC3).is_none());
        INSTANCES
            .write()
            .unwrap()
            .retain(|i| i.key != 0xA1 && i.key != 0xB2);
    }

    #[test]
    fn physical_devices_keep_first_instance() {
        let pd = vk::PhysicalDevice::from_raw;
        record_physical_devices(0x51, &[pd(0x5001), pd(0x5002)]);
        record_physical_devices(0x52, &[pd(0x5002), pd(0x5003)]);
        let mut mine: Vec<(u64, usize)> = PHYSICAL_DEVICES
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|(h, _)| (0x5001..=0x5003).contains(h))
            .collect();
        mine.sort();
        assert_eq!(mine, [(0x5001, 0x51), (0x5002, 0x51), (0x5003, 0x52)]);
        PHYSICAL_DEVICES
            .lock()
            .unwrap()
            .retain(|(h, _)| !(0x5001..=0x5003).contains(h));
    }

    #[test]
    fn queues_remember_their_family() {
        let d = fake_device();
        let q = vk::Queue::from_raw;
        remember_queue(&d, vk::Queue::null(), 3);
        remember_queue(&d, q(0x10), 0);
        remember_queue(&d, q(0x20), 1);
        remember_queue(&d, q(0x10), 2);
        assert_eq!(
            d.state.lock().unwrap().queue_families,
            [(0x10, 2), (0x20, 1)]
        );
    }

    #[test]
    fn devices_are_found_by_key() {
        DEVICES.insert(0xD1, fake_device());
        assert!(find_device(0xD1).is_some());
        assert!(find_device(0xD2).is_none());
        assert!(DEVICES.remove(0xD1).is_some());
    }

    #[test]
    fn process_names_and_blacklist() {
        let name = |c: &[u8]| process_name(c);
        assert_eq!(
            name(b"/usr/bin/gamescope\0-W\0w1920\0"),
            Some("gamescope".into())
        );
        assert_eq!(name(b"vkcube\0"), Some("vkcube".into()));
        assert_eq!(
            name(b"/opt/wine/bin/wine64-preloader\0C:\\Games\\EA\\EADesktop.exe\0"),
            Some("eadesktop.exe".into())
        );
        assert_eq!(
            name(b"Z:\\home\\u\\Game\\game.exe\0-dx12\0"),
            Some("game.exe".into())
        );
        assert_eq!(name(b"wine\0"), None);
        assert_eq!(name(b""), None);
        for n in ["gamescope", "steamwebhelper", "eadesktop.exe"] {
            assert!(BLACKLIST.contains(&n), "{n}");
        }
        assert!(!BLACKLIST.contains(&"game.exe"));
        assert!(
            BLACKLIST.windows(2).all(|w| w[0] < w[1]),
            "sorted, no duplicates"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri gives each function-pointer cast its own address")]
    fn null_instance_answers_create_device() {
        let ours = void_fn!(create_device, vk::PFN_vkCreateDevice);
        let got = unsafe {
            glimmerhud_GetInstanceProcAddr(vk::Instance::null(), c"vkCreateDevice".as_ptr())
        };
        assert_eq!(addr(got), addr(ours));
        let none = unsafe {
            glimmerhud_GetInstanceProcAddr(vk::Instance::null(), c"vkQueuePresentKHR".as_ptr())
        };
        assert!(none.is_none());
    }

    #[test]
    fn hud_band_joins_app_damage() {
        let area = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 10 },
            extent: vk::Extent2D {
                width: 1920,
                height: 24,
            },
        };
        let app_rect = vk::RectLayerKHR {
            offset: vk::Offset2D { x: 100, y: 200 },
            extent: vk::Extent2D {
                width: 50,
                height: 60,
            },
            layer: 0,
        };
        let app_region = vk::PresentRegionKHR {
            rectangle_count: 1,
            p_rectangles: &app_rect,
            ..Default::default()
        };
        let tail = vk::BaseInStructure::default();
        let app = vk::PresentRegionsKHR {
            p_next: (&tail as *const vk::BaseInStructure<'_>).cast(),
            swapchain_count: 1,
            p_regions: &app_region,
            ..Default::default()
        };
        let head =
            unsafe { head_present_regions((&app as *const vk::PresentRegionsKHR<'_>).cast()) };
        assert!(head.is_some());
        assert!(unsafe { head_present_regions(std::ptr::null()) }.is_none());
        assert!(
            unsafe { head_present_regions((&tail as *const vk::BaseInStructure<'_>).cast()) }
                .is_none()
        );

        let mut rects = Vec::new();
        let mut region = vk::PresentRegionKHR::default();
        let out = unsafe { with_hud_damage(&app, area, &mut rects, &mut region) };
        assert_eq!(out.p_next, app.p_next, "the rest of the chain is kept");
        let r = unsafe { *out.p_regions };
        let got = unsafe { std::slice::from_raw_parts(r.p_rectangles, r.rectangle_count as usize) };
        let flat: Vec<(i32, i32, u32, u32)> = got
            .iter()
            .map(|g| (g.offset.x, g.offset.y, g.extent.width, g.extent.height))
            .collect();
        assert_eq!(flat, [(100, 200, 50, 60), (0, 10, 1920, 24)]);

        // No rectangles means "whole image": left alone.
        let whole = vk::PresentRegionKHR::default();
        let app_whole = vk::PresentRegionsKHR {
            swapchain_count: 1,
            p_regions: &whole,
            ..Default::default()
        };
        let mut rects = Vec::new();
        let mut region = vk::PresentRegionKHR::default();
        let out = unsafe { with_hud_damage(&app_whole, area, &mut rects, &mut region) };
        assert_eq!(out.p_regions, app_whole.p_regions);
        assert!(rects.is_empty());
    }

    #[test]
    fn find_link_walks_chain() {
        let mut callback = LayerDeviceCreateInfo {
            s_type: vk::StructureType::from_raw(LOADER_DEVICE_CREATE_INFO),
            p_next: std::ptr::null(),
            function: LOADER_DATA_CALLBACK,
            layer_info: std::ptr::null_mut(),
        };
        let callback_ptr: *mut LayerDeviceCreateInfo = &raw mut callback;
        let mut link = LayerDeviceCreateInfo {
            s_type: vk::StructureType::from_raw(LOADER_DEVICE_CREATE_INFO),
            p_next: callback_ptr as *const c_void,
            function: LAYER_LINK_INFO,
            layer_info: std::ptr::null_mut(),
        };
        let link_ptr: *mut LayerDeviceCreateInfo = &raw mut link;
        let other = vk::PhysicalDeviceFeatures2 {
            p_next: link_ptr as *mut c_void,
            ..Default::default()
        };
        let head = &raw const other as *const c_void;
        unsafe {
            let found: *mut LayerDeviceCreateInfo =
                find_link(head, LOADER_DEVICE_CREATE_INFO, LAYER_LINK_INFO);
            assert_eq!(found, link_ptr);
            let found: *mut LayerDeviceCreateInfo =
                find_link(head, LOADER_DEVICE_CREATE_INFO, LOADER_DATA_CALLBACK);
            assert_eq!(found, callback_ptr);
            let none: *mut LayerDeviceCreateInfo =
                find_link(head, LOADER_INSTANCE_CREATE_INFO, LAYER_LINK_INFO);
            assert!(none.is_null());
            let none: *mut LayerDeviceCreateInfo =
                find_link(std::ptr::null(), LOADER_DEVICE_CREATE_INFO, LAYER_LINK_INFO);
            assert!(none.is_null());
        }
    }

    #[test]
    fn key_reads_dispatch_pointer() {
        let table = 0xABCDusize;
        let object: [usize; 2] = [table, 0];
        let queue = vk::Queue::from_raw(object.as_ptr() as u64);
        assert_eq!(unsafe { key(queue) }, table);
    }
}

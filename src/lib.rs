//! glimmerhud: Vulkan layer that draws a discreet one-line frame-time HUD.
//!
//! It sits between the game (or DXVK / VKD3D-Proton) and the driver, measures the
//! time between presents and draws `FPS · ms` into the image just before it is shown.

mod overlay;
mod stats;

use ash::vk;
use ash::vk::Handle;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::sync::{LazyLock, Mutex};

use overlay::Overlay;
use stats::FrameStats;

// ---- Loader <-> layer interface (vk_layer.h, not part of ash) ----

const LOADER_INSTANCE_CREATE_INFO: i32 = 47;
const LOADER_DEVICE_CREATE_INFO: i32 = 48;
const LAYER_LINK_INFO: i32 = 0;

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

/// Walks a pNext chain looking for the loader's link-info struct of the given sType.
unsafe fn find_link<T>(mut p: *const c_void, s_type: i32) -> *mut T {
    #[repr(C)]
    struct Header {
        s_type: vk::StructureType,
        p_next: *const c_void,
        function: i32,
    }
    while !p.is_null() {
        let h = unsafe { &*(p as *const Header) };
        if h.s_type.as_raw() == s_type && h.function == LAYER_LINK_INFO {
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

// ---- Per-instance / per-device state ----

struct InstanceData {
    next_gipa: vk::PFN_vkGetInstanceProcAddr,
    instance: ash::Instance,
}

struct SwapchainData {
    format: vk::Format,
    extent: vk::Extent2D,
    overlay: Option<Overlay>,
    /// Overlay creation failed once: present this swapchain untouched from now on.
    failed: bool,
}

struct DeviceData {
    next_gdpa: vk::PFN_vkGetDeviceProcAddr,
    device: ash::Device,
    swapchain_fn: Option<ash::khr::swapchain::DeviceFn>,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    /// Per queue family: can it run graphics work (needed to draw)?
    graphics_families: Vec<bool>,
    queue_families: HashMap<u64, u32>,
    swapchains: HashMap<u64, SwapchainData>,
    stats: FrameStats,
}

impl DeviceData {
    /// Draws the HUD for a single-swapchain present; returns the semaphore to present with.
    unsafe fn draw_overlay(&mut self, queue: vk::Queue, info: &vk::PresentInfoKHR<'_>) -> Option<vk::Semaphore> {
        if info.swapchain_count != 1 {
            return None;
        }
        let family = *self.queue_families.get(&queue.as_raw())?;
        if !self.graphics_families.get(family as usize).copied().unwrap_or(false) {
            return None;
        }
        let swapchain = unsafe { *info.p_swapchains };
        let image_index = unsafe { *info.p_image_indices };
        let sc = self.swapchains.get_mut(&swapchain.as_raw())?;
        if sc.failed {
            return None;
        }
        if sc.overlay.is_none() {
            let sfn = self.swapchain_fn.as_ref()?;
            let images = unsafe { swapchain_images(&self.device, sfn, swapchain) }.ok()?;
            match unsafe { Overlay::new(&self.device, &self.mem_props, family, sc.format, sc.extent, &images) } {
                Ok(o) => sc.overlay = Some(o),
                Err(e) => {
                    eprintln!("glimmerhud: no se pudo crear el overlay ({e:?}); se desactiva en esta ventana");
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
            unsafe { std::slice::from_raw_parts(info.p_wait_semaphores, info.wait_semaphore_count as usize) }
        };
        match unsafe { overlay.draw(&self.device, queue, image_index, wait, self.stats.hud_text()) } {
            Ok(sem) => Some(sem),
            Err(e) => {
                eprintln!("glimmerhud: fallo al dibujar ({e:?})");
                None
            }
        }
    }

    unsafe fn destroy_overlays(&mut self) {
        for sc in self.swapchains.values_mut() {
            if let Some(mut o) = sc.overlay.take() {
                unsafe { o.destroy(&self.device) };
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
        (sfn.get_swapchain_images_khr)(dev.handle(), swapchain, &mut count, std::ptr::null_mut()).result()?;
        let mut images = vec![vk::Image::null(); count as usize];
        (sfn.get_swapchain_images_khr)(dev.handle(), swapchain, &mut count, images.as_mut_ptr()).result()?;
        images.truncate(count as usize);
        Ok(images)
    }
}

static INSTANCES: LazyLock<Mutex<HashMap<usize, InstanceData>>> = LazyLock::new(Default::default);
/// Physical device handle -> key of the instance it belongs to.
static PHYSICAL_DEVICES: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Default::default);
static DEVICES: LazyLock<Mutex<HashMap<usize, DeviceData>>> = LazyLock::new(Default::default);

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

// ---- Instance ----

unsafe extern "system" fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Instance,
) -> vk::Result {
    unsafe {
        let link: *mut LayerInstanceCreateInfo = find_link((*info).p_next, LOADER_INSTANCE_CREATE_INFO);
        if link.is_null() || (*link).layer_info.is_null() {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        let next_gipa = (*(*link).layer_info).next_gipa;
        (*link).layer_info = (*(*link).layer_info).next;

        let Some(next_create) = cast::<vk::PFN_vkCreateInstance>(next_gipa(vk::Instance::null(), c"vkCreateInstance".as_ptr()))
        else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let r = next_create(info, alloc, out);
        if r != vk::Result::SUCCESS {
            return r;
        }
        let handle = *out;
        let instance = ash::Instance::load_with(|n| as_loader(next_gipa(handle, n.as_ptr())), handle);
        if let Ok(pds) = instance.enumerate_physical_devices() {
            let mut map = PHYSICAL_DEVICES.lock().unwrap();
            for pd in pds {
                map.insert(pd.as_raw(), key(handle));
            }
        }
        INSTANCES.lock().unwrap().insert(key(handle), InstanceData { next_gipa, instance });
        r
    }
}

unsafe extern "system" fn destroy_instance(instance: vk::Instance, alloc: *const vk::AllocationCallbacks<'_>) {
    unsafe {
        let k = key(instance);
        let data = INSTANCES.lock().unwrap().remove(&k);
        PHYSICAL_DEVICES.lock().unwrap().retain(|_, v| *v != k);
        if let Some(d) = data {
            (d.instance.fp_v1_0().destroy_instance)(instance, alloc);
        }
    }
}

// ---- Device ----

unsafe extern "system" fn create_device(
    physical_device: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Device,
) -> vk::Result {
    unsafe {
        let link: *mut LayerDeviceCreateInfo = find_link((*info).p_next, LOADER_DEVICE_CREATE_INFO);
        if link.is_null() || (*link).layer_info.is_null() {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        let next_gipa = (*(*link).layer_info).next_gipa;
        let next_gdpa = (*(*link).layer_info).next_gdpa;
        (*link).layer_info = (*(*link).layer_info).next;

        let Some(next_create) = cast::<vk::PFN_vkCreateDevice>(next_gipa(vk::Instance::null(), c"vkCreateDevice".as_ptr()))
        else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let r = next_create(physical_device, info, alloc, out);
        if r != vk::Result::SUCCESS {
            return r;
        }
        let dev = *out;
        let device = ash::Device::load_with(|n| as_loader(next_gdpa(dev, n.as_ptr())), dev);
        let swapchain_fn = next_gdpa(dev, c"vkQueuePresentKHR".as_ptr())
            .map(|_| ash::khr::swapchain::DeviceFn::load(|n| as_loader(next_gdpa(dev, n.as_ptr()))));

        // Memory types and queue capabilities come from the instance that owns the GPU.
        let instance_key = PHYSICAL_DEVICES.lock().unwrap().get(&physical_device.as_raw()).copied();
        let (mem_props, graphics_families) = instance_key
            .and_then(|k| {
                let instances = INSTANCES.lock().unwrap();
                let inst = &instances.get(&k)?.instance;
                let mem = inst.get_physical_device_memory_properties(physical_device);
                let families = inst
                    .get_physical_device_queue_family_properties(physical_device)
                    .iter()
                    .map(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                    .collect();
                Some((mem, families))
            })
            .unwrap_or_default();

        DEVICES.lock().unwrap().insert(
            key(dev),
            DeviceData {
                next_gdpa,
                device,
                swapchain_fn,
                mem_props,
                graphics_families,
                queue_families: HashMap::new(),
                swapchains: HashMap::new(),
                stats: FrameStats::new(),
            },
        );
        r
    }
}

unsafe extern "system" fn destroy_device(device: vk::Device, alloc: *const vk::AllocationCallbacks<'_>) {
    unsafe {
        let data = DEVICES.lock().unwrap().remove(&key(device));
        if let Some(mut d) = data {
            d.destroy_overlays();
            (d.device.fp_v1_0().destroy_device)(device, alloc);
        }
    }
}

unsafe extern "system" fn get_device_queue(device: vk::Device, family: u32, index: u32, out: *mut vk::Queue) {
    unsafe {
        let Some(next) = DEVICES.lock().unwrap().get(&key(device)).map(|d| d.device.fp_v1_0().get_device_queue) else {
            return;
        };
        next(device, family, index, out);
        if let Some(d) = DEVICES.lock().unwrap().get_mut(&key(device)) {
            d.queue_families.insert((*out).as_raw(), family);
        }
    }
}

unsafe extern "system" fn get_device_queue2(device: vk::Device, info: *const vk::DeviceQueueInfo2<'_>, out: *mut vk::Queue) {
    unsafe {
        let Some(next) = DEVICES.lock().unwrap().get(&key(device)).map(|d| d.device.fp_v1_1().get_device_queue2) else {
            return;
        };
        next(device, info, out);
        if !(*out).is_null()
            && let Some(d) = DEVICES.lock().unwrap().get_mut(&key(device))
        {
            d.queue_families.insert((*out).as_raw(), (*info).queue_family_index);
        }
    }
}

// ---- Swapchain ----

unsafe extern "system" fn create_swapchain(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SwapchainKHR,
) -> vk::Result {
    unsafe {
        let next = DEVICES
            .lock()
            .unwrap()
            .get(&key(device))
            .and_then(|d| d.swapchain_fn.as_ref().map(|s| s.create_swapchain_khr));
        let Some(next) = next else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        // We render into the images, so they must be usable as color attachments
        // (every surface supports this usage, the spec guarantees it).
        let mut ci = *info;
        ci.image_usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
        let r = next(device, &ci, alloc, out);
        if r == vk::Result::SUCCESS
            && let Some(d) = DEVICES.lock().unwrap().get_mut(&key(device))
        {
            d.swapchains.insert(
                (*out).as_raw(),
                SwapchainData { format: ci.image_format, extent: ci.image_extent, overlay: None, failed: false },
            );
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
        let next = {
            let mut devices = DEVICES.lock().unwrap();
            let Some(d) = devices.get_mut(&key(device)) else { return };
            if let Some(mut o) = d.swapchains.remove(&swapchain.as_raw()).and_then(|s| s.overlay) {
                o.destroy(&d.device);
            }
            d.swapchain_fn.as_ref().map(|s| s.destroy_swapchain_khr)
        };
        if let Some(next) = next {
            next(device, swapchain, alloc);
        }
    }
}

unsafe extern "system" fn queue_present(queue: vk::Queue, info: *const vk::PresentInfoKHR<'_>) -> vk::Result {
    unsafe {
        let mut present_info = *info;
        let overlay_done;
        let next = {
            let mut devices = DEVICES.lock().unwrap();
            let Some(d) = devices.get_mut(&key(queue)) else {
                return vk::Result::ERROR_DEVICE_LOST;
            };
            d.stats.on_present();
            overlay_done = d.draw_overlay(queue, &*info);
            d.swapchain_fn.as_ref().map(|s| s.queue_present_khr)
        };
        // The HUD submit already waited on the game's semaphores; present waits on ours.
        if let Some(sem) = &overlay_done {
            present_info.wait_semaphore_count = 1;
            present_info.p_wait_semaphores = sem;
        }
        match next {
            Some(present) => present(queue, &present_info),
            None => vk::Result::ERROR_DEVICE_LOST,
        }
    }
}

// ---- Proc-addr entry points (named in the layer manifest) ----

fn device_hook(name: &CStr) -> vk::PFN_vkVoidFunction {
    match name.to_bytes() {
        b"vkGetDeviceProcAddr" => void_fn!(glimmerhud_GetDeviceProcAddr, vk::PFN_vkGetDeviceProcAddr),
        b"vkDestroyDevice" => void_fn!(destroy_device, vk::PFN_vkDestroyDevice),
        b"vkGetDeviceQueue" => void_fn!(get_device_queue, vk::PFN_vkGetDeviceQueue),
        b"vkGetDeviceQueue2" => void_fn!(get_device_queue2, vk::PFN_vkGetDeviceQueue2),
        b"vkCreateSwapchainKHR" => void_fn!(create_swapchain, vk::PFN_vkCreateSwapchainKHR),
        b"vkDestroySwapchainKHR" => void_fn!(destroy_swapchain, vk::PFN_vkDestroySwapchainKHR),
        b"vkQueuePresentKHR" => void_fn!(queue_present, vk::PFN_vkQueuePresentKHR),
        _ => None,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn glimmerhud_GetInstanceProcAddr(
    instance: vk::Instance,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let n = unsafe { CStr::from_ptr(name) };
    let ours = match n.to_bytes() {
        b"vkGetInstanceProcAddr" => void_fn!(glimmerhud_GetInstanceProcAddr, vk::PFN_vkGetInstanceProcAddr),
        b"vkCreateInstance" => void_fn!(create_instance, vk::PFN_vkCreateInstance),
        b"vkDestroyInstance" => void_fn!(destroy_instance, vk::PFN_vkDestroyInstance),
        b"vkCreateDevice" => void_fn!(create_device, vk::PFN_vkCreateDevice),
        _ => device_hook(n),
    };
    if ours.is_some() || instance == vk::Instance::null() {
        return ours;
    }
    let next = INSTANCES.lock().unwrap().get(&unsafe { key(instance) }).map(|d| d.next_gipa);
    next.and_then(|gipa| unsafe { gipa(instance, name) })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn glimmerhud_GetDeviceProcAddr(
    device: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let n = unsafe { CStr::from_ptr(name) };
    let next = DEVICES.lock().unwrap().get(&unsafe { key(device) }).map(|d| d.next_gdpa);
    let forwarded = next.and_then(|gdpa| unsafe { gdpa(device, name) });
    // Only intercept what the driver below actually provides (e.g. no swapchain → no present hook).
    match device_hook(n) {
        Some(f) if forwarded.is_some() || n.to_bytes() == b"vkGetDeviceProcAddr" => Some(f),
        _ => forwarded,
    }
}

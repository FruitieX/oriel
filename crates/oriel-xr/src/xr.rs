//! The OpenXR session, and its GPU device as a wgpu one. The runtime creates
//! the Vulkan instance and device (`XR_KHR_vulkan_enable2`) from what wgpu
//! asks for.

use std::ffi::{CStr, c_void};

use anyhow::{Context, Result, anyhow, bail};
use ash::vk::{self, Handle};
use openxr as xr;
use wgpu::hal::{self, api::Vulkan};

pub type Session = xr::Session<xr::Vulkan>;

pub const VIEWS: xr::ViewConfigurationType = xr::ViewConfigurationType::PRIMARY_STEREO;

pub struct Xr {
    pub instance: xr::Instance,
    pub session: Session,
    pub waiter: xr::FrameWaiter,
    pub stream: xr::FrameStream<xr::Vulkan>,
    /// Blend modes of the headset: with `ALPHA_BLEND` (or `ADDITIVE`) the
    /// room can be seen.
    pub blend_modes: Vec<xr::EnvironmentBlendMode>,
    pub max_layers: usize,
    /// Of pictures for the compositor.
    pub format: wgpu::TextureFormat,
    /// The Steam Frame's controllers have a name of their own.
    pub frame_controllers: bool,
    // After the session, which uses them.
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub adapter: wgpu::Adapter,
}

const FRAME_CONTROLLERS: &[u8] = b"XR_VALVE_frame_controller_interaction\0";

impl Xr {
    pub fn new() -> Result<Self> {
        let entry = crate::runtime::load()?;
        let available = entry.enumerate_extensions()?;
        if !available.khr_vulkan_enable2 {
            bail!("the VR runtime does not support Vulkan");
        }
        let mut wanted = xr::ExtensionSet::default();
        wanted.khr_vulkan_enable2 = true;
        let frame_controllers = available
            .other
            .iter()
            .any(|e| strip(e) == strip(FRAME_CONTROLLERS));
        if frame_controllers {
            wanted.other.push(FRAME_CONTROLLERS.to_vec());
        }
        let instance = entry.create_instance(
            &xr::ApplicationInfo {
                application_name: "oriel",
                application_version: 1,
                engine_name: "oriel",
                engine_version: 1,
                api_version: xr::Version::new(1, 0, 0),
            },
            &wanted,
            &[],
            &(),
        )?;
        let properties = instance.properties()?;
        let system = instance
            .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
            .context("no headset")?;
        let blend_modes = instance.enumerate_environment_blend_modes(system, VIEWS)?;
        let max_layers = instance
            .system_properties(system)?
            .graphics_properties
            .max_layer_count as usize;
        tracing::info!(
            runtime = %properties.runtime_name,
            version = %properties.runtime_version,
            ?blend_modes,
            max_layers,
            "OpenXR ready"
        );
        // SAFETY: follows XR_KHR_vulkan_enable2's order of calls; the
        // handles are valid, and outlive the session (see the field order).
        let (device, queue, adapter, info) = unsafe { create_device(&instance, system)? };
        let (session, waiter, stream) =
            unsafe { instance.create_session::<xr::Vulkan>(system, &info) }
                .context("start a VR session")?;
        let formats = session.enumerate_swapchain_formats()?;
        let format = [
            (
                vk::Format::R8G8B8A8_SRGB,
                wgpu::TextureFormat::Rgba8UnormSrgb,
            ),
            (
                vk::Format::B8G8R8A8_SRGB,
                wgpu::TextureFormat::Bgra8UnormSrgb,
            ),
        ]
        .into_iter()
        .find(|(raw, _)| formats.contains(&(raw.as_raw() as u32)))
        .map(|(_, f)| f)
        .context("the VR runtime takes no 8-bit pictures")?;
        Ok(Self {
            instance,
            session,
            waiter,
            stream,
            blend_modes,
            max_layers,
            format,
            frame_controllers,
            device,
            queue,
            adapter,
        })
    }

    /// The blend mode that shows the room, if there is one.
    pub fn passthrough(&self) -> Option<xr::EnvironmentBlendMode> {
        [
            xr::EnvironmentBlendMode::ALPHA_BLEND,
            xr::EnvironmentBlendMode::ADDITIVE,
        ]
        .into_iter()
        .find(|m| self.blend_modes.contains(m))
    }
}

fn strip(name: &[u8]) -> &[u8] {
    name.strip_suffix(b"\0").unwrap_or(name)
}

type Created = (
    wgpu::Device,
    wgpu::Queue,
    wgpu::Adapter,
    xr::vulkan::SessionCreateInfo,
);

unsafe fn create_device(instance: &xr::Instance, system: xr::SystemId) -> Result<Created> {
    unsafe {
        let limits = instance.graphics_requirements::<xr::Vulkan>(system)?;
        let version =
            |v: xr::Version| vk::make_api_version(0, v.major() as u32, v.minor() as u32, 0);
        let entry = ash::Entry::load().context("no Vulkan")?;
        let available = entry
            .try_enumerate_instance_version()?
            .unwrap_or(vk::API_VERSION_1_0);
        // As new as everyone takes: SteamVR on the Frame refuses 1.3.
        let api = available
            .min(version(limits.max_api_version_supported))
            .min(vk::API_VERSION_1_3)
            .max(version(limits.min_api_version_supported));
        let flags = wgpu::InstanceFlags::empty();
        let mut extensions =
            <Vulkan as hal::Api>::Instance::desired_extensions(&entry, api, flags)?;
        // No windows here.
        extensions.retain(|e| !e.to_bytes().ends_with(b"_surface"));
        let names: Vec<_> = extensions.iter().map(|e| e.as_ptr()).collect();
        let app = vk::ApplicationInfo::default()
            .application_name(c"oriel")
            .engine_name(c"wgpu-hal")
            .api_version(api);
        let info = vk::InstanceCreateInfo::default()
            .application_info(&app)
            .enabled_extension_names(&names);
        #[allow(clippy::missing_transmute_annotations)]
        let get = std::mem::transmute(entry.static_fn().get_instance_proc_addr);
        let raw = instance
            .create_vulkan_instance(system, get, &raw const info as *const c_void as _)?
            .map_err(|e| anyhow!("create a Vulkan instance: {}", vk::Result::from_raw(e)))?;
        let vk_instance = ash::Instance::load(
            entry.static_fn(),
            vk::Instance::from_raw(raw as usize as u64),
        );
        let hal_instance = <Vulkan as hal::Api>::Instance::from_raw(
            entry.clone(),
            vk_instance.clone(),
            api,
            0,
            None,
            extensions,
            flags,
            Default::default(),
            false,
            None,
        )?;
        let physical = vk::PhysicalDevice::from_raw(
            instance.vulkan_graphics_device(system, raw)? as usize as u64
        );
        let exposed = hal_instance
            .expose_adapter(physical)
            .context("the headset's GPU cannot be used")?;
        // The same as for a window (see oriel-client's renderer): DMA-BUFs
        // for hardware decoded video.
        let features = exposed.features & wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
        let device_limits = wgpu::Limits::downlevel_webgl2_defaults()
            .using_resolution(exposed.capabilities.limits.clone())
            .using_alignment(exposed.capabilities.limits.clone());
        let extensions: Vec<&'static CStr> = exposed.adapter.required_device_extensions(features);
        let mut enabled = exposed
            .adapter
            .physical_device_features(&extensions, features);
        let names: Vec<_> = extensions.iter().map(|e| e.as_ptr()).collect();
        // What wgpu uses, too.
        let family = 0;
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let info = enabled.add_to_device_create(
            vk::DeviceCreateInfo::default()
                .queue_create_infos(&queues)
                .enabled_extension_names(&names),
        );
        let raw_device = instance
            .create_vulkan_device(
                system,
                get,
                physical.as_raw() as usize as _,
                &raw const info as *const c_void as _,
            )?
            .map_err(|e| anyhow!("open the GPU: {}", vk::Result::from_raw(e)))?;
        let vk_device = ash::Device::load(
            vk_instance.fp_v1_0(),
            vk::Device::from_raw(raw_device as usize as u64),
        );
        let open = exposed.adapter.device_from_raw(
            vk_device,
            None,
            &extensions,
            features,
            &device_limits,
            &wgpu::MemoryHints::Performance,
            family,
            0,
        )?;
        let wgpu_instance = wgpu::Instance::from_hal::<Vulkan>(hal_instance);
        let adapter = wgpu_instance.create_adapter_from_hal(exposed);
        let (device, queue) = adapter.create_device_from_hal(
            open,
            &wgpu::DeviceDescriptor {
                label: Some("oriel"),
                required_features: features,
                required_limits: device_limits,
                ..Default::default()
            },
        )?;
        if !cfg!(debug_assertions) {
            device.on_uncaptured_error(std::sync::Arc::new(|e: wgpu::Error| {
                tracing::error!("GPU error: {e}");
            }));
        }
        let gpu = adapter.get_info();
        tracing::info!(
            gpu = %gpu.name,
            driver = %gpu.driver_info,
            dmabuf = !features.is_empty(),
            "GPU ready"
        );
        Ok((
            device,
            queue,
            adapter,
            xr::vulkan::SessionCreateInfo {
                instance: raw,
                physical_device: physical.as_raw() as usize as _,
                device: raw_device,
                queue_family_index: family,
                queue_index: 0,
            },
        ))
    }
}

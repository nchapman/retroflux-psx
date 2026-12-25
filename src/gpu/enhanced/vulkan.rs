//! Draws on the frontend's Vulkan device what hardware.rs has recorded.
//!
//! The scaled surfaces live here and outlast any one frame. A frontend may
//! drop a frame's command buffer, for instance while it skips frames, so work
//! on these surfaces goes to the queue separately. Only the last step, from
//! the display's surface onto the frontend's image, is part of the frame.
//!
//! Vulkan 1.0 without optional features is enough. Nothing frees resources on
//! `Drop`, because the device may already be gone by then.
use super::hardware::{Batch, Hardware, MAX_LINKS};
use super::{MAX_ROWS, MAX_SOFTWARE_SHIFT, Picture, STRIDE};
use crate::gpu::Gpu;
use bytemuck::NoUninit;
use retroflux_graphics::vulkan::{
    FORMAT, VkContext, VkFrame,
    ash::{Device, util::read_spv, vk},
};
use retroflux_sdk::{Generation, GraphicsError, Renderer, VkRequirements};
use std::collections::BTreeMap;
use std::ptr::NonNull;

/// Submissions that the GPU can have in progress.
const FLIGHTS: usize = 3;
/// Bytes to submit at once, unless a single batch has more.
const MAX_UPLOAD: usize = 16 << 20;
/// A GPU that takes longer has hung.
const TIMEOUT: u64 = 5_000_000_000;

type Outcome<T> = Result<T, vk::Result>;

macro_rules! spirv {
    ($($name:literal),*) => {
        [$(include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".spv")).as_slice()),*]
    };
}

/// Shaders for each scale. See build.rs.
const DRAW: [&[u8]; 4] = spirv!("draw0", "draw1", "draw2", "draw3");
const KEEP: [&[u8]; 4] = spirv!("keep0", "keep1", "keep2", "keep3");
const SHOW: [&[u8]; 4] = spirv!("show0", "show1", "show2", "show3");
const PRESENT: [&[u8]; 2] = spirv!("corner", "present");

/// Bindings in hardware.wgsl.
mod binding {
    pub const SURFACE: u32 = 0;
    pub const VRAM: u32 = 1;
    pub const PRIMS: u32 = 2;
    pub const LINKS: u32 = 3;
    pub const TILES: u32 = 4;
    pub const PALETTES: u32 = 5;
    pub const SCRATCH: u32 = 6;
    pub const KEPT_LINES: u32 = 7;
    pub const KEPT: u32 = 8;
    pub const SHOWN: u32 = 9;
    pub const WOVEN: u32 = 10;
    pub const VIDEO: u32 = 11;
    pub const PICTURE: u32 = 0;
}

/// Storage buffers of the kernel with the most.
const MOST_BUFFERS: u32 = 7;

pub(crate) struct Vulkan {
    /// Changes whenever recording has to start over.
    id: Generation,
    limits: vk::PhysicalDeviceLimits,
    present: Present,
    scene: Option<Scene>,
    /// The device has run out of memory at this scale.
    too_large: Option<u32>,
}

impl Vulkan {
    /// Compare with [`super::Enhanced::renderer`].
    pub fn id(&self) -> Generation {
        self.id
    }

    /// Prepare to draw at this scale, or at the largest that the GPU can do.
    /// If that is less than software would draw, leave it to software. Either
    /// way the renderer gets a new identity.
    pub fn open(&mut self, context: &VkContext, wanted: u32) -> Result<Option<u32>, GraphicsError> {
        self.id = Generation::new();
        if let Some(scene) = self.scene.take() {
            // Frames that show the old scene can still be in progress.
            let idle = finish(context, |_| ());
            if let Err(e) = idle {
                self.scene = Some(scene);
                return Err(e.into());
            }
            scene.release(context.device());
            self.present.forget();
        }
        let mut reason = String::new();
        for shift in (wanted.min(MAX_SOFTWARE_SHIFT)..=wanted).rev() {
            let obstacle = if self.too_large.is_some_and(|largest| shift >= largest) {
                Some("it has too little memory")
            } else {
                obstacle(&self.limits, &heaps(context), shift)
            };
            let scene = match obstacle {
                Some(obstacle) => Err(obstacle.to_owned()),
                None => Scene::new(context, shift).map_err(|e| e.to_string()),
            };
            match scene {
                Ok(scene) => {
                    self.scene = Some(scene);
                    return Ok(Some(shift));
                }
                Err(e) => reason = e,
            }
        }
        eprintln!("PSX: drawing in software, without the GPU: {reason}");
        Ok(None)
    }

    /// Hand the GPU what the current picture needs. Returns false if it has
    /// no memory for that at this scale: [`Self::open`] it again.
    pub(super) fn submit(
        &mut self,
        context: &VkContext,
        recorded: &mut Hardware,
    ) -> Result<bool, GraphicsError> {
        let scene = self.scene.as_mut().ok_or("no PlayStation renderer")?;
        let mut rest = recorded.ready();
        while !rest.is_empty() {
            let mut size = 0;
            let count = rest
                .iter()
                .take_while(|batch| {
                    let fits = size == 0 || size + upload_size(batch) <= MAX_UPLOAD;
                    size += upload_size(batch);
                    fits
                })
                .count();
            let (now, later) = rest.split_at(count);
            match scene.reserve(context.device(), now) {
                Err(
                    vk::Result::ERROR_OUT_OF_HOST_MEMORY
                    | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
                    | vk::Result::ERROR_MEMORY_MAP_FAILED,
                ) => {
                    self.too_large = Some(scene.shift);
                    self.id = Generation::new();
                    return Ok(false);
                }
                reserved => reserved?,
            }
            scene.submit(context, now)?;
            rest = later;
        }
        recorded.drawn();
        Ok(true)
    }

    /// Let buffers no longer grow.
    #[cfg(test)]
    pub fn use_up_memory(&mut self) {
        self.scene.as_mut().unwrap().heaps.memory_type_count = 0;
    }

    #[cfg(test)]
    pub fn limit_buffers(&mut self, bytes: u32) {
        self.limits.max_storage_buffer_range = bytes;
    }

    /// Every scaled pixel, once the GPU is done.
    #[cfg(test)]
    pub fn surface(&self, context: &VkContext) -> Vec<u16> {
        let scene = self.scene.as_ref().unwrap();
        let device = context.device();
        let size = scene.surface.size;
        let usage = vk::BufferUsageFlags::TRANSFER_DST;
        let copy = Buffer::new(device, &scene.heaps, size, usage, Memory::Host).unwrap();
        finish(context, |command| {
            let all = [vk::BufferCopy::default().size(size)];
            barrier(device, command, Access::DONE, Access::COPIED);
            // SAFETY: Both buffers have this size and usage, and outlive the copy.
            unsafe { device.cmd_copy_buffer(command, scene.surface.handle, copy.handle, &all) };
            barrier(device, command, Access::COPIED, Access::HOST);
        })
        .unwrap();
        let words = copy.map.unwrap().cast::<u32>().as_ptr();
        // SAFETY: The mapping has this many aligned words. The GPU has written
        // them all and is idle.
        let words = unsafe { std::slice::from_raw_parts(words, size as usize / 4) };
        let pixels = words.iter().map(|&pixel| pixel as u16).collect();
        copy.release(device);
        pixels
    }
}

impl Renderer<VkContext, Gpu> for Vulkan {
    const REQUIREMENTS: VkRequirements = VkRequirements::GRAPHICS_COMPUTE;

    fn create(context: &VkContext) -> Result<Self, GraphicsError> {
        // SAFETY: The physical device belongs to this instance.
        let properties = unsafe {
            context
                .instance()
                .get_physical_device_properties(context.physical())
        };
        Ok(Self {
            id: Generation::new(),
            limits: properties.limits,
            present: Present::new(context)?,
            scene: None,
            too_large: None,
        })
    }

    fn render(&mut self, frame: VkFrame<'_>, gpu: &Gpu) -> Result<(), GraphicsError> {
        let source = match gpu.picture() {
            Picture::Hardware(shot) => {
                let scene = self
                    .scene
                    .as_ref()
                    .filter(|_| gpu.renderer() == Some(self.id))
                    .ok_or("PlayStation picture is on another renderer")?;
                Shown::Scene {
                    woven: &scene.woven,
                    x: shot.x as u32,
                    stride: (STRIDE << scene.shift) as u32,
                    size: [shot.width, shot.height],
                }
            }
            Picture::Pixels(pixels, width, height) => Shown::Pixels(pixels, [width, height]),
        };
        self.present.draw(&frame, &source)
    }

    fn destroy(self, context: &VkContext) {
        if let Some(scene) = self.scene {
            scene.release(context.device());
        }
        self.present.release(context.device());
    }
}

/// Why the device cannot draw at this scale.
fn obstacle(limits: &vk::PhysicalDeviceLimits, heaps: &Heaps, shift: u32) -> Option<&'static str> {
    let surface = (4 * 1024 * 512) << (2 * shift);
    let largest = surface.max(MAX_LINKS * 32).max(MAX_UPLOAD) as u32;
    let width = (STRIDE << shift) as u32;
    if limits.max_per_stage_descriptor_storage_buffers < MOST_BUFFERS
        || limits.max_descriptor_set_storage_buffers < MOST_BUFFERS
        || limits.max_per_stage_resources < MOST_BUFFERS
    {
        Some("it binds too few buffers")
    } else if limits.max_storage_buffer_range < largest {
        Some("its buffers are too small for this resolution")
    } else if limits.max_image_dimension2_d < width || limits.max_framebuffer_width < width {
        Some("its images are too small for this resolution")
    } else if !roomy(heaps, shift) {
        Some("it has too little memory for this resolution")
    } else {
        None
    }
}

/// Whether the largest pictures leave most of the memory to others. Where the
/// GPU shares the system's, a driver may promise more than there is, and the
/// system would end the frontend instead of failing an allocation.
fn roomy(heaps: &Heaps, shift: u32) -> bool {
    // The surface, as much scratch, what is on display and three images.
    let pixels = 2 * 1024 * 512 + STRIDE * MAX_ROWS + 3 * 640 * 480;
    let size = (4 * pixels as u64) << (2 * shift);
    let heaps = heaps.memory_heaps_as_slice().iter();
    let local = heaps.filter(|heap| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL));
    local.map(|heap| heap.size).max() >= Some(4 * size)
}

type Heaps = vk::PhysicalDeviceMemoryProperties;

fn heaps(context: &VkContext) -> Heaps {
    // SAFETY: The physical device belongs to this instance.
    unsafe {
        context
            .instance()
            .get_physical_device_memory_properties(context.physical())
    }
}

#[derive(Clone, Copy)]
enum Memory {
    Device,
    /// Mapped and coherent.
    Host,
}

impl Memory {
    /// What to look for, best first.
    fn wanted(self) -> [vk::MemoryPropertyFlags; 2] {
        use vk::MemoryPropertyFlags as Flags;
        let mapped = Flags::HOST_VISIBLE | Flags::HOST_COHERENT;
        match self {
            Self::Device => [Flags::DEVICE_LOCAL, Flags::empty()],
            Self::Host => [mapped | Flags::DEVICE_LOCAL, mapped],
        }
    }

    /// Every suitable type of these, best first.
    fn kinds(self, heaps: &Heaps, allowed: u32) -> Vec<u32> {
        let mut kinds = Vec::new();
        for wanted in self.wanted() {
            for (i, kind) in (0..).zip(heaps.memory_types_as_slice()) {
                let suits = allowed & (1 << i) != 0 && kind.property_flags.contains(wanted);
                if suits && !kinds.contains(&i) {
                    kinds.push(i);
                }
            }
        }
        kinds
    }
}

/// A buffer with memory of its own.
#[derive(Default)]
struct Buffer {
    handle: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
    map: Option<NonNull<u8>>,
}

impl Buffer {
    fn new(
        device: &Device,
        heaps: &Heaps,
        size: u64,
        usage: vk::BufferUsageFlags,
        memory: Memory,
    ) -> Outcome<Self> {
        let info = vk::BufferCreateInfo::default().size(size).usage(usage);
        // SAFETY: The buffer is private to this queue family.
        let handle = unsafe { device.create_buffer(&info, None)? };
        let mut buffer = Self {
            handle,
            size,
            ..Self::default()
        };
        if let Err(e) = buffer.allocate(device, heaps, memory) {
            buffer.release(device);
            return Err(e);
        }
        Ok(buffer)
    }

    fn allocate(&mut self, device: &Device, heaps: &Heaps, memory: Memory) -> Outcome<()> {
        // SAFETY: The buffer belongs to this device.
        let needs = unsafe { device.get_buffer_memory_requirements(self.handle) };
        let mut result = Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY);
        for kind in memory.kinds(heaps, needs.memory_type_bits) {
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind);
            // SAFETY: The device has this memory type. The best one can be
            // small, so failure only means to try the next.
            result = unsafe { device.allocate_memory(&info, None) };
            if result.is_ok() {
                break;
            }
        }
        self.memory = result?;
        // SAFETY: This memory is new, large enough, of a type that the buffer
        // allows, and mappable if it was chosen for that.
        unsafe {
            device.bind_buffer_memory(self.handle, self.memory, 0)?;
            if matches!(memory, Memory::Host) {
                let flags = vk::MemoryMapFlags::empty();
                let map = device.map_memory(self.memory, 0, vk::WHOLE_SIZE, flags)?;
                self.map = NonNull::new(map.cast());
            }
        }
        Ok(())
    }

    /// The GPU must be done with it.
    fn release(self, device: &Device) {
        // SAFETY: The caller has retired all use. Null handles are allowed,
        // and freeing memory unmaps it.
        unsafe {
            device.destroy_buffer(self.handle, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// Fills a mapped buffer from the start.
struct Upload<'a> {
    buffer: &'a mut Buffer,
    end: usize,
}

impl Upload<'_> {
    /// Append at a multiple of the elements' size, and return which.
    fn push<T: NoUninit>(&mut self, elements: &[T]) -> u32 {
        let index = self.end.div_ceil(size_of::<T>());
        let bytes: &[u8] = bytemuck::cast_slice(elements);
        let start = index * size_of::<T>();
        self.end = start + bytes.len();
        assert!(self.end as u64 <= self.buffer.size, "upload is too large");
        let map = self.buffer.map.expect("uploads are mapped");
        // SAFETY: The mapping has room, as just checked. We borrow the buffer
        // exclusively and the GPU is not using it.
        unsafe {
            map.add(start)
                .copy_from_nonoverlapping(NonNull::from(bytes).cast(), bytes.len());
        }
        index as u32
    }
}

/// At least what [`Placed::new`] takes.
fn upload_size(batch: &Batch) -> usize {
    fn size<T>(elements: &[T]) -> usize {
        size_of_val(elements) + size_of::<T>()
    }
    size(&batch.prims)
        + size(&batch.links)
        + size(&batch.lines)
        + size(&batch.kept)
        + size(&batch.tiles)
        + size(&batch.palettes)
        + size(&batch.video)
        + size(&batch.native)
}

/// Where a batch's parts are in the upload, in elements.
struct Placed {
    /// Primitives, links, tiles and palettes.
    draw: [u32; 4],
    keep: [u32; 4],
    show: [u32; 4],
    native: u32,
}

impl Placed {
    fn new(batch: &Batch, upload: &mut Upload<'_>) -> Self {
        let draw = [
            upload.push(&batch.prims),
            upload.push(&batch.links),
            upload.push(&batch.tiles),
            upload.push(&batch.palettes),
        ];
        Self {
            draw,
            keep: [upload.push(&batch.kept), 0, 0, 0],
            show: [upload.push(&batch.lines), upload.push(&batch.video), 0, 0],
            native: upload.push(&batch.native),
        }
    }
}

/// Stages and accesses on one side of a dependency.
#[derive(Clone, Copy)]
struct Access(vk::PipelineStageFlags, vk::AccessFlags);

impl Access {
    /// Shaders and updates of native VRAM.
    const NEXT: Self = Self(
        vk::PipelineStageFlags::from_raw(
            vk::PipelineStageFlags::COMPUTE_SHADER.as_raw()
                | vk::PipelineStageFlags::TRANSFER.as_raw(),
        ),
        vk::AccessFlags::from_raw(
            vk::AccessFlags::SHADER_READ.as_raw()
                | vk::AccessFlags::SHADER_WRITE.as_raw()
                | vk::AccessFlags::TRANSFER_WRITE.as_raw(),
        ),
    );
    const FRAME: Self = Self(
        vk::PipelineStageFlags::FRAGMENT_SHADER,
        vk::AccessFlags::SHADER_READ,
    );
    #[cfg(test)]
    const COPIED: Self = Self(
        vk::PipelineStageFlags::TRANSFER,
        vk::AccessFlags::from_raw(
            vk::AccessFlags::TRANSFER_READ.as_raw() | vk::AccessFlags::TRANSFER_WRITE.as_raw(),
        ),
    );
    #[cfg(test)]
    const HOST: Self = Self(vk::PipelineStageFlags::HOST, vk::AccessFlags::HOST_READ);
}

fn barrier(device: &Device, command: vk::CommandBuffer, before: Access, after: Access) {
    let memory = vk::MemoryBarrier::default()
        .src_access_mask(before.1)
        .dst_access_mask(after.1);
    let flags = vk::DependencyFlags::empty();
    // SAFETY: The command buffer is recording outside a render pass, and each
    // `Access` pairs stages with accesses they support.
    unsafe {
        device.cmd_pipeline_barrier(command, before.0, after.0, flags, &[memory], &[], &[]);
    }
}

fn command_pool(context: &VkContext) -> Outcome<(vk::CommandPool, vk::CommandBuffer)> {
    let device = context.device();
    let info = vk::CommandPoolCreateInfo::default()
        .flags(vk::CommandPoolCreateFlags::TRANSIENT)
        .queue_family_index(context.family());
    // SAFETY: The device was created with this queue family.
    let pool = unsafe { device.create_command_pool(&info, None)? };
    let info = vk::CommandBufferAllocateInfo::default()
        .command_pool(pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    // SAFETY: The pool is new, so nothing else uses it.
    match unsafe { device.allocate_command_buffers(&info) } {
        Ok(commands) => Ok((pool, commands[0])),
        Err(e) => {
            // SAFETY: As above.
            unsafe { device.destroy_command_pool(pool, None) };
            Err(e)
        }
    }
}

/// Run commands after all earlier work on the queue, and wait for all of it.
/// Not for anything that happens every frame.
fn finish(context: &VkContext, record: impl FnOnce(vk::CommandBuffer)) -> Outcome<()> {
    let device = context.device();
    let (pool, command) = command_pool(context)?;
    let begin =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    // SAFETY: The pool, command buffer and fence are used only here. A fence
    // also waits for everything submitted before it. If waiting fails, the
    // objects are still in use, so leave them to the device.
    unsafe {
        let fence = match device.create_fence(&vk::FenceCreateInfo::default(), None) {
            Ok(fence) => fence,
            Err(e) => {
                device.destroy_command_pool(pool, None);
                return Err(e);
            }
        };
        let submitted = (|| {
            device.begin_command_buffer(command, &begin)?;
            record(command);
            device.end_command_buffer(command)?;
            let commands = [command];
            context.submit(
                &[vk::SubmitInfo::default().command_buffers(&commands)],
                fence,
            )
        })();
        if submitted.is_ok() {
            device.wait_for_fences(&[fence], true, TIMEOUT)?;
        }
        device.destroy_fence(fence, None);
        device.destroy_command_pool(pool, None);
        submitted
    }
}

fn shader(device: &Device, bytes: &[u8]) -> Outcome<vk::ShaderModule> {
    let words = read_spv(&mut std::io::Cursor::new(bytes)).expect("build.rs writes SPIR-V");
    let info = vk::ShaderModuleCreateInfo::default().code(&words);
    // SAFETY: build.rs validates the shader, which needs no optional features.
    unsafe { device.create_shader_module(&info, None) }
}

fn storage_layout(
    device: &Device,
    stage: vk::ShaderStageFlags,
    bindings: &[u32],
) -> Outcome<vk::DescriptorSetLayout> {
    let bindings: Vec<_> = bindings
        .iter()
        .map(|&binding| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(stage)
        })
        .collect();
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: Binding numbers are distinct.
    unsafe { device.create_descriptor_set_layout(&info, None) }
}

/// A layout with one descriptor set and the shader's `start`.
fn pipeline_layout(
    device: &Device,
    stage: vk::ShaderStageFlags,
    set: vk::DescriptorSetLayout,
) -> Outcome<vk::PipelineLayout> {
    let (sets, constants) = (
        [set],
        [vk::PushConstantRange::default().stage_flags(stage).size(16)],
    );
    let info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(&sets)
        .push_constant_ranges(&constants);
    // SAFETY: The set layout is live, and every device has 128 bytes of
    // push constants.
    unsafe { device.create_pipeline_layout(&info, None) }
}

fn descriptor_pool(device: &Device, sets: u32, buffers: u32) -> Outcome<vk::DescriptorPool> {
    let sizes = [vk::DescriptorPoolSize::default()
        .ty(vk::DescriptorType::STORAGE_BUFFER)
        .descriptor_count(buffers)];
    let info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(sets)
        .pool_sizes(&sizes);
    // SAFETY: Plain creation.
    unsafe { device.create_descriptor_pool(&info, None) }
}

fn descriptor_set(
    device: &Device,
    pool: vk::DescriptorPool,
    layout: vk::DescriptorSetLayout,
) -> Outcome<vk::DescriptorSet> {
    let layouts = [layout];
    let info = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(pool)
        .set_layouts(&layouts);
    // SAFETY: Pool and layout are live, and only this thread uses the pool.
    Ok(unsafe { device.allocate_descriptor_sets(&info)? }[0])
}

/// The GPU must not be using the set.
fn write_set(device: &Device, set: vk::DescriptorSet, buffers: &[(u32, &Buffer)]) {
    let infos: Vec<_> = buffers
        .iter()
        .map(|(_, buffer)| {
            [vk::DescriptorBufferInfo::default()
                .buffer(buffer.handle)
                .range(vk::WHOLE_SIZE)]
        })
        .collect();
    let writes: Vec<_> = buffers
        .iter()
        .zip(&infos)
        .map(|(&(binding, _), info)| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(info)
        })
        .collect();
    // SAFETY: The caller has retired the set. Its layout has these bindings,
    // and all buffers are live and allow storage.
    unsafe { device.update_descriptor_sets(&writes, &[]) };
}

/// A compute shader with its layouts.
#[derive(Default)]
struct Kernel {
    set: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

impl Kernel {
    fn create(
        &mut self,
        device: &Device,
        code: &[u8],
        entry: &std::ffi::CStr,
        bindings: &[u32],
    ) -> Outcome<()> {
        let stage = vk::ShaderStageFlags::COMPUTE;
        self.set = storage_layout(device, stage, bindings)?;
        self.layout = pipeline_layout(device, stage, self.set)?;
        let module = shader(device, code)?;
        let info = vk::ComputePipelineCreateInfo::default()
            .layout(self.layout)
            .stage(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(stage)
                    .module(module)
                    .name(entry),
            );
        // SAFETY: The shader has this entry point, and the layout has all of
        // its bindings. A module is no longer needed after creation.
        unsafe {
            let pipelines =
                device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
            device.destroy_shader_module(module, None);
            self.pipeline = pipelines.map_err(|(_, e)| e)?[0];
        }
        Ok(())
    }

    fn dispatch(
        &self,
        device: &Device,
        command: vk::CommandBuffer,
        set: vk::DescriptorSet,
        start: [u32; 4],
        [columns, rows]: [u32; 2],
    ) {
        let point = vk::PipelineBindPoint::COMPUTE;
        // SAFETY: The command buffer is recording, and the set fits the
        // layout. All sizes stay below the 65535 groups every device allows:
        // no more than 128 columns, and rows for each tile or scaled line.
        unsafe {
            device.cmd_bind_pipeline(command, point, self.pipeline);
            device.cmd_bind_descriptor_sets(command, point, self.layout, 0, &[set], &[]);
            device.cmd_push_constants(
                command,
                self.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                bytemuck::bytes_of(&start),
            );
            device.cmd_dispatch(command, columns, rows, 1);
        }
    }

    fn release(self, device: &Device) {
        // SAFETY: The caller has retired all use. Null handles are allowed.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set, None);
        }
    }
}

/// One submission and what it needs while the GPU works on it.
#[derive(Default)]
struct Flight {
    upload: Buffer,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    /// Signaled unless the GPU is working on this.
    fence: vk::Fence,
    draw: vk::DescriptorSet,
    keep: vk::DescriptorSet,
    show: vk::DescriptorSet,
    /// Whether the sets have the current buffers.
    bound: bool,
}

/// Scaled VRAM, the display's surface and everything that draws them.
#[derive(Default)]
struct Scene {
    shift: u32,
    heaps: Heaps,
    draw: Kernel,
    keep: Kernel,
    show: Kernel,
    surface: Buffer,
    vram: Buffer,
    scratch: Buffer,
    woven: Buffer,
    sets: vk::DescriptorPool,
    flights: [Flight; FLIGHTS],
    /// The flight that has waited the longest.
    next: usize,
}

impl Scene {
    fn new(context: &VkContext, shift: u32) -> Outcome<Self> {
        let mut scene = Self {
            shift,
            heaps: heaps(context),
            ..Self::default()
        };
        if let Err(e) = scene.create(context) {
            scene.release(context.device());
            return Err(e);
        }
        Ok(scene)
    }

    fn create(&mut self, context: &VkContext) -> Outcome<()> {
        use binding::*;
        let device = context.device();
        let at = self.shift as usize;
        let inputs = [SURFACE, VRAM, PRIMS, LINKS, TILES, PALETTES, SCRATCH];
        self.draw.create(device, DRAW[at], c"draw", &inputs)?;
        let inputs = [SURFACE, KEPT_LINES, KEPT];
        self.keep.create(device, KEEP[at], c"keep", &inputs)?;
        let inputs = [SURFACE, SHOWN, WOVEN, VIDEO];
        self.show.create(device, SHOW[at], c"show", &inputs)?;

        let storage = vk::BufferUsageFlags::STORAGE_BUFFER;
        let from = storage | vk::BufferUsageFlags::TRANSFER_SRC;
        let to = storage | vk::BufferUsageFlags::TRANSFER_DST;
        let words = |native: usize| (4 * native as u64) << (2 * self.shift);
        let heaps = &self.heaps;
        let buffer = |size, usage| Buffer::new(device, heaps, size, usage, Memory::Device);
        self.surface = buffer(words(1024 * 512), from)?;
        self.woven = buffer(words(STRIDE * MAX_ROWS), storage)?;
        self.vram = buffer(2 * 1024 * 512, to)?;
        self.scratch = buffer(words(1024), storage)?;

        self.sets = descriptor_pool(device, 3 * FLIGHTS as u32, 14 * FLIGHTS as u32)?;
        let signaled = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);
        for flight in &mut self.flights {
            (flight.pool, flight.command) = command_pool(context)?;
            // SAFETY: Plain creation.
            flight.fence = unsafe { device.create_fence(&signaled, None)? };
            flight.draw = descriptor_set(device, self.sets, self.draw.set)?;
            flight.keep = descriptor_set(device, self.sets, self.keep.set)?;
            flight.show = descriptor_set(device, self.sets, self.show.set)?;
        }
        Ok(())
    }

    /// The GPU must be done with all of it.
    fn release(self, device: &Device) {
        for kernel in [self.draw, self.keep, self.show] {
            kernel.release(device);
        }
        for buffer in [self.surface, self.vram, self.scratch, self.woven] {
            buffer.release(device);
        }
        for flight in self.flights {
            flight.upload.release(device);
            // SAFETY: The caller has retired all use. Null handles are allowed.
            unsafe {
                device.destroy_fence(flight.fence, None);
                device.destroy_command_pool(flight.pool, None);
            }
        }
        // SAFETY: As above.
        unsafe { device.destroy_descriptor_pool(self.sets, None) };
    }

    /// Make room for these batches. Nothing is lost if that fails.
    fn reserve(&mut self, device: &Device, batches: &[Batch]) -> Outcome<()> {
        self.reserve_scratch(device, batches)?;
        self.prepare_flight(device, batches.iter().map(upload_size).sum())
    }

    /// The GPU must have room for them: see [`Self::reserve`].
    fn submit(&mut self, context: &VkContext, batches: &[Batch]) -> Result<(), GraphicsError> {
        let device = context.device();
        let flight = &mut self.flights[self.next];
        let mut upload = Upload {
            buffer: &mut flight.upload,
            end: 0,
        };
        let placed: Vec<_> = batches
            .iter()
            .map(|batch| Placed::new(batch, &mut upload))
            .collect();
        let flight = &self.flights[self.next];
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: The flight is retired, so its pool can be reset.
        unsafe {
            device.reset_command_pool(flight.pool, vk::CommandPoolResetFlags::empty())?;
            device.begin_command_buffer(flight.command, &begin)?;
        }
        for (batch, placed) in batches.iter().zip(&placed) {
            self.record(device, flight, batch, placed);
        }
        barrier(device, flight.command, Access::DONE, Access::FRAME);
        let commands = [flight.command];
        let submission = [vk::SubmitInfo::default().command_buffers(&commands)];
        // SAFETY: The commands use only the scene's resources, which stay
        // until the fence tells that the GPU is done.
        unsafe {
            device.end_command_buffer(flight.command)?;
            device.reset_fences(&[flight.fence])?;
            context.submit(&submission, flight.fence)?;
        }
        self.next = (self.next + 1) % FLIGHTS;
        Ok(())
    }

    fn wait(&self, device: &Device, fences: &[vk::Fence]) -> Outcome<()> {
        // SAFETY: These are our fences. Each is signaled or submitted.
        unsafe { device.wait_for_fences(fences, true, TIMEOUT) }
    }

    fn reserve_scratch(&mut self, device: &Device, batches: &[Batch]) -> Outcome<()> {
        let pixels = batches.iter().map(|b| b.scratch).max().unwrap_or(0);
        let size = 4 * pixels.next_power_of_two() as u64;
        if size > self.scratch.size {
            // All flights share it.
            self.wait(device, &self.flights.each_ref().map(|f| f.fence))?;
            let usage = vk::BufferUsageFlags::STORAGE_BUFFER;
            let larger = Buffer::new(device, &self.heaps, size, usage, Memory::Device)?;
            std::mem::replace(&mut self.scratch, larger).release(device);
            for flight in &mut self.flights {
                flight.bound = false;
            }
        }
        Ok(())
    }

    /// Wait for the next flight and make room in it.
    fn prepare_flight(&mut self, device: &Device, size: usize) -> Outcome<()> {
        use binding::*;
        self.wait(device, &[self.flights[self.next].fence])?;
        let flight = &mut self.flights[self.next];
        if size as u64 > flight.upload.size {
            let size = size.next_power_of_two().max(1 << 20) as u64;
            let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC;
            let larger = Buffer::new(device, &self.heaps, size, usage, Memory::Host)?;
            std::mem::replace(&mut flight.upload, larger).release(device);
            flight.bound = false;
        }
        if !flight.bound {
            let upload = &flight.upload;
            write_set(
                device,
                flight.draw,
                &[
                    (SURFACE, &self.surface),
                    (VRAM, &self.vram),
                    (PRIMS, upload),
                    (LINKS, upload),
                    (TILES, upload),
                    (PALETTES, upload),
                    (SCRATCH, &self.scratch),
                ],
            );
            let buffers = [
                (SURFACE, &self.surface),
                (KEPT_LINES, upload),
                (KEPT, &self.scratch),
            ];
            write_set(device, flight.keep, &buffers);
            let buffers = [
                (SURFACE, &self.surface),
                (SHOWN, upload),
                (WOVEN, &self.woven),
                (VIDEO, upload),
            ];
            write_set(device, flight.show, &buffers);
            flight.bound = true;
        }
        Ok(())
    }

    fn record(&self, device: &Device, flight: &Flight, batch: &Batch, placed: &Placed) {
        let command = flight.command;
        barrier(device, command, Access::DONE, Access::NEXT);
        let regions: Vec<_> = batch
            .regions()
            .map(|[from, to, length]| {
                vk::BufferCopy::default()
                    .src_offset(2 * (placed.native as usize + from) as u64)
                    .dst_offset(2 * to as u64)
                    .size(2 * length as u64)
            })
            .collect();
        if !regions.is_empty() {
            let (from, to) = (flight.upload.handle, self.vram.handle);
            // SAFETY: The regions are within the batch's pixels and VRAM, and
            // do not overlap.
            unsafe { device.cmd_copy_buffer(command, from, to, &regions) };
        }
        if let Some(width) = batch.kept.iter().map(|line| line[3]).max() {
            let size = [width.div_ceil(64), (batch.kept.len() as u32) << self.shift];
            self.keep
                .dispatch(device, command, flight.keep, placed.keep, size);
        }
        if !batch.lines.is_empty() {
            // The frontend may still be showing the last picture.
            barrier(device, command, Access::FRAME, Access::NEXT);
        }
        if let Some(width) = batch.lines.iter().map(|line| line[4]).max() {
            let size = [
                (width << self.shift).div_ceil(64),
                (batch.lines.len() as u32) << self.shift,
            ];
            self.show
                .dispatch(device, command, flight.show, placed.show, size);
        }
        if !batch.tiles.is_empty() {
            barrier(device, command, Access::DONE, Access::NEXT);
            let size = [16, batch.tiles.len() as u32];
            self.draw
                .dispatch(device, command, flight.draw, placed.draw, size);
        }
    }
}

impl Access {
    /// Results of shaders and updates of native VRAM, and what they read.
    const DONE: Self = Self(
        Self::NEXT.0,
        vk::AccessFlags::from_raw(
            vk::AccessFlags::SHADER_WRITE.as_raw() | vk::AccessFlags::TRANSFER_WRITE.as_raw(),
        ),
    );
}

/// A picture for the frontend, one pixel per word.
enum Shown<'a> {
    Scene {
        woven: &'a Buffer,
        x: u32,
        stride: u32,
        size: [usize; 2],
    },
    /// Drawn by software. Tightly packed XRGB8888.
    Pixels(&'a [u32], [usize; 2]),
}

/// One of the frontend's images and what we need to draw to it.
struct Target {
    image: Generation,
    framebuffer: vk::Framebuffer,
    sets: vk::DescriptorPool,
    set: vk::DescriptorSet,
    /// What the set has.
    bound: vk::Buffer,
    pixels: Buffer,
}

/// Fills the frontend's image with a part of a buffer.
#[derive(Default)]
struct Present {
    heaps: Heaps,
    pass: vk::RenderPass,
    set: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    targets: BTreeMap<u32, Target>,
}

impl Present {
    fn new(context: &VkContext) -> Outcome<Self> {
        let device = context.device();
        let mut present = Self {
            heaps: heaps(context),
            ..Self::default()
        };
        if let Err(e) = present.create(device) {
            present.release(device);
            return Err(e);
        }
        Ok(present)
    }

    fn create(&mut self, device: &Device) -> Outcome<()> {
        let stage = vk::ShaderStageFlags::FRAGMENT;
        self.set = storage_layout(device, stage, &[binding::PICTURE])?;
        self.layout = pipeline_layout(device, stage, self.set)?;
        let layout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        let attachments = [vk::AttachmentDescription::default()
            .format(FORMAT)
            .samples(vk::SampleCountFlags::TYPE_1)
            // We draw every pixel. Do not load old ones, which matters to
            // tiled GPUs.
            .load_op(vk::AttachmentLoadOp::DONT_CARE)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(layout)
            .final_layout(layout)];
        let colors = [vk::AttachmentReference::default().layout(layout)];
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&colors)];
        let info = vk::RenderPassCreateInfo::default()
            .attachments(&attachments)
            .subpasses(&subpasses);
        // SAFETY: The only subpass uses the only attachment.
        self.pass = unsafe { device.create_render_pass(&info, None)? };
        let vertex = shader(device, PRESENT[0])?;
        let fragment = shader(device, PRESENT[1]);
        let pipeline = fragment.and_then(|fragment| {
            let pipeline = self.create_pipeline(device, vertex, fragment);
            // SAFETY: Modules are no longer needed after creation.
            unsafe { device.destroy_shader_module(fragment, None) };
            pipeline
        });
        // SAFETY: As above.
        unsafe { device.destroy_shader_module(vertex, None) };
        self.pipeline = pipeline?;
        Ok(())
    }

    fn create_pipeline(
        &self,
        device: &Device,
        vertex: vk::ShaderModule,
        fragment: vk::ShaderModule,
    ) -> Outcome<vk::Pipeline> {
        let stage = |stage, module, name| {
            vk::PipelineShaderStageCreateInfo::default()
                .stage(stage)
                .module(module)
                .name(name)
        };
        let stages = [
            stage(vk::ShaderStageFlags::VERTEX, vertex, c"corner"),
            stage(vk::ShaderStageFlags::FRAGMENT, fragment, c"present"),
        ];
        let input = vk::PipelineVertexInputStateCreateInfo::default();
        let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.);
        let samples = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let colors = [vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&colors);
        let states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&states);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&input)
            .input_assembly_state(&assembly)
            .viewport_state(&viewport)
            .rasterization_state(&raster)
            .multisample_state(&samples)
            .color_blend_state(&blend)
            .dynamic_state(&dynamic)
            .layout(self.layout)
            .render_pass(self.pass);
        // SAFETY: The shaders have these entry points, and the state needs no
        // optional features.
        unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
            .map(|pipelines| pipelines[0])
            .map_err(|(_, e)| e)
    }

    /// Buffers that the targets refer to are about to go away.
    fn forget(&mut self) {
        for target in self.targets.values_mut() {
            target.bound = vk::Buffer::null();
        }
    }

    /// The target for this frame. The host has retired its last use.
    fn target(&mut self, frame: &VkFrame<'_>) -> Outcome<&mut Target> {
        let device = frame.device();
        let current = self.targets.get(&frame.slot());
        if current.is_none_or(|target| target.image != frame.target_id()) {
            let target = self.create_target(frame)?;
            if let Some(old) = self.targets.insert(frame.slot(), target) {
                old.release(device);
            }
        }
        Ok(self.targets.get_mut(&frame.slot()).expect("just inserted"))
    }

    fn create_target(&self, frame: &VkFrame<'_>) -> Outcome<Target> {
        let device = frame.device();
        let mut target = Target {
            image: frame.target_id(),
            framebuffer: vk::Framebuffer::null(),
            sets: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            bound: vk::Buffer::null(),
            pixels: Buffer::default(),
        };
        let result = (|| {
            target.sets = descriptor_pool(device, 1, 1)?;
            target.set = descriptor_set(device, target.sets, self.set)?;
            let (width, height) = frame.extent();
            let views = [frame.view()];
            let info = vk::FramebufferCreateInfo::default()
                .render_pass(self.pass)
                .attachments(&views)
                .width(width)
                .height(height)
                .layers(1);
            // SAFETY: The view has the pass's format and this extent.
            target.framebuffer = unsafe { device.create_framebuffer(&info, None)? };
            Ok(())
        })();
        if let Err(e) = result {
            target.release(device);
            return Err(e);
        }
        Ok(target)
    }

    fn draw(&mut self, frame: &VkFrame<'_>, shown: &Shown<'_>) -> Result<(), GraphicsError> {
        let (width, height) = frame.extent();
        let (Shown::Scene { size, .. } | Shown::Pixels(_, size)) = shown;
        if *size != [width as usize, height as usize] {
            return Err("PlayStation picture and frame differ in size".into());
        }
        let device = frame.device();
        let heaps = self.heaps;
        let target = self.target(frame)?;
        let (buffer, start) = match *shown {
            Shown::Scene {
                woven, x, stride, ..
            } => (woven, [x, stride, 0, 0]),
            Shown::Pixels(pixels, _) => {
                target.upload(device, &heaps, pixels)?;
                (&target.pixels, [0, width, 0, 0])
            }
        };
        if target.bound != buffer.handle {
            write_set(device, target.set, &[(binding::PICTURE, buffer)]);
            target.bound = buffer.handle;
        }
        let (framebuffer, set) = (target.framebuffer, target.set);
        self.record(frame, framebuffer, set, start);
        Ok(())
    }

    fn record(
        &self,
        frame: &VkFrame<'_>,
        framebuffer: vk::Framebuffer,
        set: vk::DescriptorSet,
        start: [u32; 4],
    ) {
        let (device, command) = (frame.device(), frame.command());
        let (width, height) = frame.extent();
        let area = vk::Rect2D::default().extent(vk::Extent2D { width, height });
        let begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.pass)
            .framebuffer(framebuffer)
            .render_area(area);
        let viewport = vk::Viewport::default()
            .width(width as f32)
            .height(height as f32)
            .max_depth(1.);
        let point = vk::PipelineBindPoint::GRAPHICS;
        let stage = vk::ShaderStageFlags::FRAGMENT;
        // SAFETY: The host is recording this command buffer outside a render
        // pass, and its image has the layout that the pass expects.
        unsafe {
            device.cmd_begin_render_pass(command, &begin, vk::SubpassContents::INLINE);
            device.cmd_bind_pipeline(command, point, self.pipeline);
            device.cmd_set_viewport(command, 0, &[viewport]);
            device.cmd_set_scissor(command, 0, &[area]);
            device.cmd_bind_descriptor_sets(command, point, self.layout, 0, &[set], &[]);
            let start = bytemuck::bytes_of(&start);
            device.cmd_push_constants(command, self.layout, stage, 0, start);
            device.cmd_draw(command, 3, 1, 0, 0);
            device.cmd_end_render_pass(command);
        }
    }

    /// The GPU must be done with all of it.
    fn release(self, device: &Device) {
        for target in self.targets.into_values() {
            target.release(device);
        }
        // SAFETY: The caller has retired all use. Null handles are allowed.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_render_pass(self.pass, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set, None);
        }
    }
}

impl Target {
    fn upload(&mut self, device: &Device, heaps: &Heaps, pixels: &[u32]) -> Outcome<()> {
        let size = size_of_val(pixels) as u64;
        if size > self.pixels.size {
            let usage = vk::BufferUsageFlags::STORAGE_BUFFER;
            let larger = Buffer::new(device, heaps, size, usage, Memory::Host)?;
            std::mem::replace(&mut self.pixels, larger).release(device);
            self.bound = vk::Buffer::null();
        }
        let mut upload = Upload {
            buffer: &mut self.pixels,
            end: 0,
        };
        upload.push(pixels);
        Ok(())
    }

    fn release(self, device: &Device) {
        // SAFETY: The caller has retired all use. Null handles are allowed.
        unsafe {
            device.destroy_framebuffer(self.framebuffer, None);
            device.destroy_descriptor_pool(self.sets, None);
        }
        self.pixels.release(device);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_must_hold_the_surface_at_its_scale() {
        let plenty = memory(&[], 8 << 30);
        let least = vk::PhysicalDeviceLimits {
            max_per_stage_descriptor_storage_buffers: 7,
            max_descriptor_set_storage_buffers: 24,
            max_per_stage_resources: 128,
            // What Vulkan guarantees is just enough for 8x.
            max_storage_buffer_range: 1 << 27,
            max_image_dimension2_d: 4096,
            max_framebuffer_width: 4096,
            ..Default::default()
        };
        assert_eq!(obstacle(&least, &plenty, 2), None);
        assert!(obstacle(&least, &plenty, 3).is_some_and(|e| e.contains("images")));
        let large = vk::PhysicalDeviceLimits {
            max_image_dimension2_d: 8192,
            max_framebuffer_width: 8192,
            ..least
        };
        assert_eq!(obstacle(&large, &plenty, 3), None);
        let few = vk::PhysicalDeviceLimits {
            max_per_stage_descriptor_storage_buffers: 4,
            ..large
        };
        assert!(obstacle(&few, &plenty, 1).is_some());
        let small = vk::PhysicalDeviceLimits {
            max_storage_buffer_range: 1 << 26,
            ..large
        };
        assert!(obstacle(&small, &plenty, 3).is_some_and(|e| e.contains("buffers")));
        assert_eq!(obstacle(&small, &plenty, 2), None);
    }

    fn memory(kinds: &[vk::MemoryPropertyFlags], size: u64) -> Heaps {
        let mut heaps = Heaps {
            memory_type_count: kinds.len() as u32,
            memory_heap_count: 1,
            ..Default::default()
        };
        for (slot, &kind) in heaps.memory_types.iter_mut().zip(kinds) {
            slot.property_flags = kind;
        }
        heaps.memory_heaps[0] = vk::MemoryHeap {
            size,
            flags: vk::MemoryHeapFlags::DEVICE_LOCAL,
        };
        heaps
    }

    #[test]
    fn a_picture_must_leave_most_memory_to_others() {
        let fits = |gigabytes: u64, shift| roomy(&memory(&[], gigabytes << 30), shift);
        assert!(fits(4, 3));
        assert!(!fits(1, 3));
        assert!(fits(1, 2));
        assert!(!roomy(&Heaps::default(), 0));
    }

    #[test]
    fn every_suitable_kind_of_memory_is_tried_once() {
        use vk::MemoryPropertyFlags as Flags;
        let mapped = Flags::HOST_VISIBLE | Flags::HOST_COHERENT;
        let local = Flags::DEVICE_LOCAL;
        let heaps = memory(&[Flags::empty(), local, mapped, local | mapped, local], 1);
        assert_eq!(Memory::Device.kinds(&heaps, 0b11111), [1, 3, 4, 0, 2]);
        assert_eq!(Memory::Device.kinds(&heaps, 0b00101), [0, 2]);
        assert_eq!(Memory::Host.kinds(&heaps, 0b11111), [3, 2]);
        assert!(Memory::Host.kinds(&heaps, 0b10011).is_empty());
    }
}

//! Draws on the frontend's Vulkan device what scene.rs has recorded.
//!
//! The scaled surfaces live here and outlast any one frame. A frontend may
//! drop a frame's command buffer, for instance while it skips frames, so work
//! on these surfaces goes to the queue separately. Only the last step, from
//! the display's surface onto the frontend's image, is part of the frame.
//!
//! Vulkan 1.0 without optional features is enough. Nothing frees resources on
//! `Drop`, because the device may already be gone by then.
use super::hardware::{Drawer, Limits, open_largest};
use super::pages::{LAYERS, PAGE};
use super::passes::{Blend, Kind, Variant, dither, dither_scale, steps};
use super::scene::{Batch, Draw, Vertex};
use super::{MAX_ROWS, Picture, Rect, STRIDE, pack};
use crate::gpu::Gpu;
use bytemuck::{NoUninit, Pod, Zeroable};
use retroflux_graphics::vulkan::{
    FORMAT, VkContext, VkFrame,
    ash::{Device, util::read_spv, vk},
};
use retroflux_sdk::{Generation, GraphicsError, Renderer, VkRequirements};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::mem::{MaybeUninit, offset_of};
use std::ptr::NonNull;

/// Submissions that the GPU can have in progress.
const FLIGHTS: usize = 3;
/// A GPU that takes longer has hung.
const TIMEOUT: u64 = 5_000_000_000;
/// Bytes that a submission uploads at most, unless one batch needs more.
const MAX_UPLOAD: usize = 16 << 20;

/// Of the surface and the texture pages: a bit of mask, then red, green and
/// blue. Every device can blend onto this and sample it.
const COLORS: vk::Format = vk::Format::A1R5G5B5_UNORM_PACK16;
const DISPLAY: vk::Format = vk::Format::R8G8B8A8_UNORM;
/// Of 24-bit pixels that software has drawn.
const XRGB: vk::Format = vk::Format::B8G8R8A8_UNORM;

/// The GPU has not finished in time, and may still go on.
const HUNG: vk::Result = vk::Result::TIMEOUT;

type Outcome<T> = Result<T, vk::Result>;

/// Definitions and the module for each. See build.rs.
mod shaders {
    include!(concat!(env!("OUT_DIR"), "/scene.rs"));
    pub const CORNER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/corner.spv"));
    pub const PRESENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/present.spv"));
}

/// Bindings in scene.glsl.
mod binding {
    pub const PAGES: u32 = 0;
    pub const IMAGE: u32 = 1;
    pub const DITHER: u32 = 2;
    pub const SAMPLER: u32 = 3;
}

/// `Start` in scene.glsl.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Start {
    to_clip: [f32; 2],
    /// Scaled rows per native one, and the parity of those to leave alone.
    skip: [i32; 2],
    dither_scale: f32,
}

pub(crate) struct Vulkan {
    id: Generation,
    limits: Limits,
    /// Whether the device draws to the formats that we use.
    formats: bool,
    present: Present,
    scene: Option<Scene>,
    /// The device has run out of memory at this scale.
    too_large: Option<u32>,
}

impl Drawer for (&mut Vulkan, &VkContext) {
    fn id(&self) -> Generation {
        self.0.id
    }

    fn open(&mut self, wanted: u32) -> Result<Option<u32>, GraphicsError> {
        let (vulkan, context) = self;
        vulkan.id = Generation::new();
        if let Some(scene) = vulkan.scene.take() {
            // Frames that show the old scene can still be in progress.
            let idle = finish(context, |_| ());
            if let Err(e) = idle {
                vulkan.scene = Some(scene);
                return Err(e.into());
            }
            scene.release(context.device());
            vulkan.present.forget();
        }
        let opened = open_largest(wanted, |shift| {
            let obstacle = if vulkan.too_large.is_some_and(|largest| shift >= largest) {
                Some("it has too little memory")
            } else if !vulkan.formats {
                Some("it cannot blend 16-bit colors")
            } else {
                vulkan.limits.obstacle(shift)
            };
            match obstacle {
                Some(obstacle) => Ok(Err(obstacle.to_owned())),
                None => match Scene::new(context, shift) {
                    Err(e @ (HUNG | vk::Result::ERROR_DEVICE_LOST)) => Err(e.into()),
                    opened => Ok(opened.map_err(|e| e.to_string())),
                },
            }
        })?;
        Ok(opened.map(|(shift, scene)| {
            vulkan.scene = Some(scene);
            shift
        }))
    }

    fn submit(&mut self, recorded: &mut super::scene::Scene) -> Result<bool, GraphicsError> {
        let (vulkan, context) = self;
        let scene = vulkan.scene.as_mut().ok_or("no PlayStation renderer")?;
        for now in submissions(recorded.ready()) {
            let reserved = scene.reserve(context.device(), now);
            let submitted = reserved
                .map_err(GraphicsError::from)
                .and_then(|()| scene.submit(context, now));
            match submitted {
                Err(e) if out_of_memory(&e) => {
                    vulkan.too_large = Some(scene.shift);
                    vulkan.id = Generation::new();
                    return Ok(false);
                }
                submitted => submitted?,
            }
        }
        recorded.drawn();
        Ok(true)
    }

    fn limits(&self) -> &Limits {
        &self.0.limits
    }

    #[cfg(test)]
    fn describe(&self) -> String {
        let (vulkan, context) = self;
        // SAFETY: The physical device belongs to this instance.
        let device = unsafe {
            context
                .instance()
                .get_physical_device_properties(context.physical())
        };
        let name = device.device_name_as_c_str().unwrap().to_string_lossy();
        format!("Vulkan, {name}, {:?}", vulkan.limits)
    }

    #[cfg(test)]
    fn use_up_memory(&mut self) {
        self.0.scene.as_mut().unwrap().heaps.memory_type_count = 0;
    }

    #[cfg(test)]
    fn limits_mut(&mut self) -> &mut Limits {
        &mut self.0.limits
    }

    #[cfg(test)]
    fn finish(&self) {
        finish(self.1, |_| ()).unwrap();
    }

    #[cfg(test)]
    fn surface(&self) -> Vec<u16> {
        let (vulkan, context) = self;
        let scene = vulkan.scene.as_ref().unwrap();
        let device = context.device();
        let [width, height] = scene.surface.image.size;
        let pixels = (width * height) as usize;
        let usage = vk::BufferUsageFlags::TRANSFER_DST;
        let copy = Buffer::new(device, &scene.heaps, 2 * pixels as u64, usage).unwrap();
        finish(context, |command| {
            let all = [vk::BufferImageCopy::default()
                .image_subresource(LAYER)
                .image_extent(extent([width, height]))];
            scene.surface.image.prepare(device, command, State::READ);
            let layout = State::READ.0;
            let written = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)];
            let (from, to) = (
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
            );
            let flags = vk::DependencyFlags::empty();
            // SAFETY: Image and buffer have this many pixels and outlive the
            // copy, and the image has this layout.
            unsafe {
                let image = scene.surface.image.handle;
                device.cmd_copy_image_to_buffer(command, image, layout, copy.handle, &all);
                device.cmd_pipeline_barrier(command, from, to, flags, &written, &[], &[]);
            }
        })
        .unwrap();
        let words = copy.map.unwrap().cast::<u16>().as_ptr();
        // SAFETY: The mapping has this many aligned pixels. The GPU has written
        // them all and is idle.
        let words = unsafe { std::slice::from_raw_parts(words, pixels) };
        // The console has red in the lowest bits.
        let native = |&p: &u16| p & 0x83e0 | p >> 10 & 31 | (p & 31) << 10;
        let pixels = words.iter().map(native).collect();
        copy.release(device);
        pixels
    }
}

impl Renderer<VkContext, Gpu> for Vulkan {
    const REQUIREMENTS: VkRequirements = VkRequirements::GRAPHICS;

    fn create(context: &VkContext) -> Result<Self, GraphicsError> {
        Ok(Self {
            id: Generation::new(),
            limits: limits(context),
            formats: formats(context),
            present: Present::new(context)?,
            scene: None,
            too_large: None,
        })
    }

    fn render(&mut self, frame: VkFrame<'_>, gpu: &Gpu) -> Result<(), GraphicsError> {
        let packed;
        let source = match gpu.picture() {
            Picture::Hardware(shot) => {
                let scene = self
                    .scene
                    .as_ref()
                    .filter(|_| gpu.renderer() == Some(self.id))
                    .ok_or("PlayStation picture is on another renderer")?;
                Shown::Scene {
                    woven: &scene.woven.image,
                    x: shot.x as u32,
                    size: [shot.width, shot.height],
                }
            }
            Picture::Pixels(pixels, width, height, stride) => {
                packed = pack(pixels, [width, height], stride);
                Shown::Pixels(&packed, [width, height])
            }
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

fn limits(context: &VkContext) -> Limits {
    // SAFETY: The physical device belongs to this instance.
    let limits = unsafe {
        context
            .instance()
            .get_physical_device_properties(context.physical())
    }
    .limits;
    Limits {
        image_size: limits
            .max_image_dimension2_d
            .min(limits.max_framebuffer_width),
        image_bytes: u64::MAX,
        memory: local_memory(&heaps(context)),
    }
}

/// Every device should, but some that translate to another API do not.
fn formats(context: &VkContext) -> bool {
    use vk::FormatFeatureFlags as Features;
    let used = Features::SAMPLED_IMAGE | Features::COLOR_ATTACHMENT_BLEND;
    // SAFETY: The physical device belongs to this instance.
    let format = unsafe {
        context
            .instance()
            .get_physical_device_format_properties(context.physical(), COLORS)
    };
    format.optimal_tiling_features.contains(used)
}

/// What the GPU's largest heap holds.
fn local_memory(heaps: &Heaps) -> u64 {
    let heaps = heaps.memory_heaps_as_slice().iter();
    let local = heaps.filter(|heap| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL));
    local.map(|heap| heap.size).max().unwrap_or(0)
}

fn out_of_memory(error: &GraphicsError) -> bool {
    matches!(
        error.downcast_ref(),
        Some(
            &vk::Result::ERROR_OUT_OF_HOST_MEMORY
                | &vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
                | &vk::Result::ERROR_MEMORY_MAP_FAILED
        )
    )
}

/// Split batches into parts to submit one after another.
fn submissions(mut rest: &[Batch]) -> impl Iterator<Item = &[Batch]> {
    std::iter::from_fn(move || {
        let mut size = 0;
        let fits = rest.iter().take_while(|batch| {
            let first = size == 0;
            size += Placed::size(batch);
            first || size <= MAX_UPLOAD
        });
        let (now, later) = rest.split_at(fits.count());
        rest = later;
        (!now.is_empty()).then_some(now)
    })
}

/// Where a submission's buffer has what a batch needs, in bytes.
struct Placed {
    texels: u64,
    video: u64,
    shows: [u64; 2],
    vertices: u64,
}

impl Placed {
    fn new(batch: &Batch, upload: &mut Upload<'_>) -> Self {
        Self {
            // Pages have the mask in the lowest bit.
            texels: upload.extend(batch.uploads.pixels.iter().map(|p| p.rotate_right(1))),
            video: upload.push(&batch.video),
            shows: batch.shows.each_ref().map(|part| upload.push(part)),
            vertices: upload.push(&batch.vertices),
        }
    }

    /// At least what [`Self::new`] takes.
    fn size(batch: &Batch) -> usize {
        size_of_val(&batch.uploads.pixels[..]).next_multiple_of(4)
            + size_of_val(&batch.video[..])
            + size_of_val(&batch.shows[0][..])
            + size_of_val(&batch.shows[1][..])
            + size_of_val(&batch.vertices[..])
    }
}

/// Fills memory that the GPU can read from the start.
struct Upload<'a> {
    room: &'a mut [MaybeUninit<u8>],
    end: usize,
}

impl<'a> Upload<'a> {
    fn new(room: &'a mut [MaybeUninit<u8>]) -> Self {
        Self { room, end: 0 }
    }

    /// Append, and return where that starts.
    fn push<T: NoUninit>(&mut self, elements: &[T]) -> u64 {
        let bytes: &[u8] = bytemuck::cast_slice(elements);
        let start = self.end;
        self.end = (start + bytes.len()).next_multiple_of(4);
        self.room[start..][..bytes.len()].write_copy_of_slice(bytes);
        start as u64
    }

    fn extend(&mut self, pixels: impl ExactSizeIterator<Item = u16>) -> u64 {
        let (start, size) = (self.end, 2 * pixels.len());
        self.end = (start + size).next_multiple_of(4);
        let room = self.room[start..][..size].as_chunks_mut().0;
        for (room, pixel) in room.iter_mut().zip(pixels) {
            *room = pixel.to_ne_bytes().map(MaybeUninit::new);
        }
        start as u64
    }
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

#[derive(Clone, Copy, PartialEq)]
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

/// Memory for one buffer or image.
fn allocate(
    device: &Device,
    heaps: &Heaps,
    needs: vk::MemoryRequirements,
    memory: Memory,
) -> Outcome<vk::DeviceMemory> {
    let mut result = Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY);
    for kind in memory.kinds(heaps, needs.memory_type_bits) {
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(kind);
        // SAFETY: The device has this memory type. The best one can be small,
        // so failure only means to try the next.
        result = unsafe { device.allocate_memory(&info, None) };
        if result.is_ok() {
            break;
        }
    }
    result
}

/// A mapped buffer with memory of its own.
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
    ) -> Outcome<Self> {
        let info = vk::BufferCreateInfo::default().size(size).usage(usage);
        // SAFETY: The buffer is private to this queue family.
        let handle = unsafe { device.create_buffer(&info, None)? };
        let mut buffer = Self {
            handle,
            size,
            ..Self::default()
        };
        if let Err(e) = buffer.allocate(device, heaps) {
            buffer.release(device);
            return Err(e);
        }
        Ok(buffer)
    }

    fn allocate(&mut self, device: &Device, heaps: &Heaps) -> Outcome<()> {
        // SAFETY: The buffer belongs to this device.
        let needs = unsafe { device.get_buffer_memory_requirements(self.handle) };
        self.memory = allocate(device, heaps, needs, Memory::Host)?;
        // SAFETY: This memory is new, large enough, mappable and of a type that
        // the buffer allows.
        unsafe {
            device.bind_buffer_memory(self.handle, self.memory, 0)?;
            let flags = vk::MemoryMapFlags::empty();
            let map = device.map_memory(self.memory, 0, vk::WHOLE_SIZE, flags)?;
            self.map = NonNull::new(map.cast());
        }
        Ok(())
    }

    /// Have room for this much, whatever is in it. The GPU must be done with
    /// it.
    fn grow(
        &mut self,
        device: &Device,
        heaps: &Heaps,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Outcome<()> {
        if size > self.size {
            let larger = Self::new(device, heaps, size, usage)?;
            std::mem::replace(self, larger).release(device);
        }
        Ok(())
    }

    /// All of it. The GPU must not be using it.
    fn room(&mut self) -> &mut [MaybeUninit<u8>] {
        let Some(map) = self.map else {
            return &mut [];
        };
        // SAFETY: The mapping has this size and lasts as long as the buffer,
        // which we borrow exclusively.
        unsafe { std::slice::from_raw_parts_mut(map.cast().as_ptr(), self.size as usize) }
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

/// What an image is for: its layout, and what uses it that way.
#[derive(Clone, Copy, Default, PartialEq)]
struct State(vk::ImageLayout, vk::PipelineStageFlags, vk::AccessFlags);

impl State {
    /// New, without contents.
    const NEW: Self = Self(
        vk::ImageLayout::UNDEFINED,
        vk::PipelineStageFlags::TOP_OF_PIPE,
        vk::AccessFlags::empty(),
    );
    const DRAWN: Self = Self(
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
        vk::AccessFlags::from_raw(
            vk::AccessFlags::COLOR_ATTACHMENT_READ.as_raw()
                | vk::AccessFlags::COLOR_ATTACHMENT_WRITE.as_raw(),
        ),
    );
    const SAMPLED: Self = Self(
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        vk::PipelineStageFlags::FRAGMENT_SHADER,
        vk::AccessFlags::SHADER_READ,
    );
    /// The source of a copy.
    const READ: Self = Self(
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        vk::PipelineStageFlags::TRANSFER,
        vk::AccessFlags::TRANSFER_READ,
    );
    const WRITTEN: Self = Self(
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::PipelineStageFlags::TRANSFER,
        vk::AccessFlags::TRANSFER_WRITE,
    );
}

/// All of an image with one layer.
const LAYER: vk::ImageSubresourceLayers = layer(0);

const fn layer(number: u32) -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        base_array_layer: number,
        layer_count: 1,
    }
}

fn extent([width, height]: [u32; 2]) -> vk::Extent3D {
    vk::Extent3D {
        width,
        height,
        depth: 1,
    }
}

fn offset(x: i32, y: i32) -> vk::Offset3D {
    vk::Offset3D { x, y, z: 0 }
}

/// An image with memory of its own.
#[derive(Default)]
struct Image {
    handle: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    size: [u32; 2],
    /// Once the GPU has done all that is recorded.
    state: Cell<State>,
}

impl Image {
    fn new(
        device: &Device,
        heaps: &Heaps,
        format: vk::Format,
        size: [usize; 2],
        usage: vk::ImageUsageFlags,
    ) -> Outcome<Self> {
        Self::layered(device, heaps, format, size, None, usage)
    }

    fn layered(
        device: &Device,
        heaps: &Heaps,
        format: vk::Format,
        size: [usize; 2],
        layers: Option<usize>,
        usage: vk::ImageUsageFlags,
    ) -> Outcome<Self> {
        let size = size.map(|v| v as u32);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(extent(size))
            .mip_levels(1)
            .array_layers(layers.unwrap_or(1) as u32)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(usage);
        // SAFETY: The caller has checked that the device allows this size. All
        // devices have as many layers and allow these uses.
        let handle = unsafe { device.create_image(&info, None)? };
        let mut image = Self {
            handle,
            size,
            state: Cell::new(State::NEW),
            ..Self::default()
        };
        if let Err(e) = image.allocate(device, heaps, format, layers.is_some()) {
            image.release(device);
            return Err(e);
        }
        Ok(image)
    }

    fn allocate(
        &mut self,
        device: &Device,
        heaps: &Heaps,
        format: vk::Format,
        layered: bool,
    ) -> Outcome<()> {
        // SAFETY: The image belongs to this device.
        let needs = unsafe { device.get_image_memory_requirements(self.handle) };
        self.memory = allocate(device, heaps, needs, Memory::Device)?;
        let info = vk::ImageViewCreateInfo::default()
            .image(self.handle)
            .view_type(if layered {
                vk::ImageViewType::TYPE_2D_ARRAY
            } else {
                vk::ImageViewType::TYPE_2D
            })
            .format(format)
            .subresource_range(Self::ALL);
        // SAFETY: This memory is new, large enough and of a type that the image
        // allows. The view has the image's own format.
        unsafe {
            device.bind_image_memory(self.handle, self.memory, 0)?;
            self.view = device.create_image_view(&info, None)?;
        }
        Ok(())
    }

    const ALL: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: vk::REMAINING_ARRAY_LAYERS,
    };

    /// Prepare for this use, after all earlier ones.
    fn prepare(&self, device: &Device, command: vk::CommandBuffer, next: State) {
        let before = self.state.replace(next);
        if before == next && matches!(next, State::SAMPLED | State::READ) {
            return;
        }
        let barrier = vk::ImageMemoryBarrier::default()
            .image(self.handle)
            .old_layout(before.0)
            .new_layout(next.0)
            .src_access_mask(before.2)
            .dst_access_mask(next.2)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(Self::ALL);
        let flags = vk::DependencyFlags::empty();
        // SAFETY: The command buffer is recording outside a render pass, the
        // image has the old layout by then, and each `State` pairs stages with
        // accesses they support.
        unsafe {
            device.cmd_pipeline_barrier(command, before.1, next.1, flags, &[], &[], &[barrier]);
        }
    }

    /// Copy parts of a buffer to it.
    fn write(
        &self,
        device: &Device,
        command: vk::CommandBuffer,
        from: vk::Buffer,
        regions: &[vk::BufferImageCopy],
    ) {
        self.prepare(device, command, State::WRITTEN);
        let layout = State::WRITTEN.0;
        // SAFETY: The command buffer is recording outside a render pass, the
        // image has this layout, and callers keep regions within both.
        unsafe { device.cmd_copy_buffer_to_image(command, from, self.handle, layout, regions) };
    }

    /// The GPU must be done with it.
    fn release(self, device: &Device) {
        // SAFETY: The caller has retired all use. Null handles are allowed.
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.handle, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// A buffer's pixels from this byte on for an image's first rows.
fn rows(start: u64, size: [u32; 2]) -> vk::BufferImageCopy {
    vk::BufferImageCopy::default()
        .buffer_offset(start)
        .image_subresource(LAYER)
        .image_extent(extent(size))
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
/// Not for anything that happens every frame. With [`HUNG`], the commands may
/// still use what they were given.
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
            let waited = device.wait_for_fences(&[fence], true, TIMEOUT);
            waited.map_err(|_| HUNG)?;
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

fn set_layout(
    device: &Device,
    bindings: &[(u32, vk::DescriptorType)],
) -> Outcome<vk::DescriptorSetLayout> {
    let bindings: Vec<_> = bindings
        .iter()
        .map(|&(binding, kind)| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(kind)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        })
        .collect();
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: Binding numbers are distinct.
    unsafe { device.create_descriptor_set_layout(&info, None) }
}

/// A layout with one descriptor set and constants of this many bytes.
fn pipeline_layout(
    device: &Device,
    set: vk::DescriptorSetLayout,
    stages: vk::ShaderStageFlags,
    size: usize,
) -> Outcome<vk::PipelineLayout> {
    let sets = [set];
    let constants = [vk::PushConstantRange::default()
        .stage_flags(stages)
        .size(size as u32)];
    let info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(&sets)
        .push_constant_ranges(&constants);
    // SAFETY: The set layout is live, and every device has 128 bytes of
    // push constants.
    unsafe { device.create_pipeline_layout(&info, None) }
}

fn descriptor_pool(
    device: &Device,
    sets: u32,
    images: u32,
    samplers: u32,
) -> Outcome<vk::DescriptorPool> {
    let size = |kind, count| {
        vk::DescriptorPoolSize::default()
            .ty(kind)
            .descriptor_count(count)
    };
    let sizes = [
        size(vk::DescriptorType::SAMPLED_IMAGE, images),
        size(vk::DescriptorType::SAMPLER, samplers),
    ];
    let info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(sets)
        .pool_sizes(if samplers == 0 { &sizes[..1] } else { &sizes });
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

/// Have a set refer to these images. The GPU must not be using it.
fn write_images(device: &Device, set: vk::DescriptorSet, images: &[(u32, vk::ImageView)]) {
    let infos: Vec<_> = images
        .iter()
        .map(|&(_, view)| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(State::SAMPLED.0)]
        })
        .collect();
    let writes: Vec<_> = images
        .iter()
        .zip(&infos)
        .map(|(&(binding, _), info)| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(info)
        })
        .collect();
    // SAFETY: The caller has retired the set. Its layout has these bindings,
    // and all views are live.
    unsafe { device.update_descriptor_sets(&writes, &[]) };
}

/// A pass that draws to one image, whose layout stays the same.
fn render_pass(
    device: &Device,
    format: vk::Format,
    load: vk::AttachmentLoadOp,
) -> Outcome<vk::RenderPass> {
    let layout = State::DRAWN.0;
    let attachments = [vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(load)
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
    unsafe { device.create_render_pass(&info, None) }
}

fn framebuffer(
    device: &Device,
    pass: vk::RenderPass,
    view: vk::ImageView,
    [width, height]: [u32; 2],
) -> Outcome<vk::Framebuffer> {
    let views = [view];
    let info = vk::FramebufferCreateInfo::default()
        .render_pass(pass)
        .attachments(&views)
        .width(width)
        .height(height)
        .layers(1);
    // SAFETY: The view has the pass's format and this extent.
    unsafe { device.create_framebuffer(&info, None) }
}

/// Draw to an area of an image from now on, with corners at the top left.
///
/// # Safety
///
/// The command buffer must be recording outside a render pass. The area must
/// lie in the framebuffer, which must suit the pass.
unsafe fn begin_pass(
    device: &Device,
    command: vk::CommandBuffer,
    pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
    [width, height]: [u32; 2],
    area: vk::Rect2D,
) {
    let begin = vk::RenderPassBeginInfo::default()
        .render_pass(pass)
        .framebuffer(framebuffer)
        .render_area(area);
    let viewport = vk::Viewport::default()
        .width(width as f32)
        .height(height as f32)
        .max_depth(1.);
    // SAFETY: See above.
    unsafe {
        device.cmd_begin_render_pass(command, &begin, vk::SubpassContents::INLINE);
        device.cmd_set_viewport(command, 0, &[viewport]);
    }
}

/// What tells one graphics pipeline from another.
struct Design<'a> {
    /// The modules of both stages and where they start.
    shaders: [&'a [u8]; 2],
    entries: [&'static CStr; 2],
    /// Whether it reads [`Vertex`].
    vertices: bool,
    blend: Blend,
    layout: vk::PipelineLayout,
    pass: vk::RenderPass,
}

fn blending(blend: Blend) -> vk::PipelineColorBlendAttachmentState {
    use vk::BlendFactor as Factor;
    let state = vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(if blend == Blend::Mask {
            vk::ColorComponentFlags::A
        } else {
            vk::ColorComponentFlags::RGBA
        })
        .blend_enable(!matches!(blend, Blend::Off | Blend::Mask))
        .color_blend_op(if blend == Blend::Subtract {
            vk::BlendOp::REVERSE_SUBTRACT
        } else {
            vk::BlendOp::ADD
        })
        .alpha_blend_op(vk::BlendOp::ADD);
    let (from, to) = match blend {
        Blend::Checked => (Factor::ONE_MINUS_DST_ALPHA, Factor::DST_ALPHA),
        Blend::Weighted => (Factor::ONE, Factor::SRC_ALPHA),
        Blend::Off | Blend::Mask | Blend::Add | Blend::Subtract => (Factor::ONE, Factor::ONE),
    };
    let state = state
        .src_color_blend_factor(from)
        .dst_color_blend_factor(to);
    if blend == Blend::Checked {
        state
            .src_alpha_blend_factor(from)
            .dst_alpha_blend_factor(to)
    } else {
        state
            .src_alpha_blend_factor(Factor::ONE)
            .dst_alpha_blend_factor(Factor::ZERO)
    }
}

fn pipeline(device: &Device, design: &Design<'_>) -> Outcome<vk::Pipeline> {
    let vertex = shader(device, design.shaders[0])?;
    let pipeline = shader(device, design.shaders[1]).and_then(|fragment| {
        let pipeline = link(device, design, [vertex, fragment]);
        // SAFETY: Modules are no longer needed after creation.
        unsafe { device.destroy_shader_module(fragment, None) };
        pipeline
    });
    // SAFETY: As above.
    unsafe { device.destroy_shader_module(vertex, None) };
    pipeline
}

fn link(
    device: &Device,
    design: &Design<'_>,
    [vertex, fragment]: [vk::ShaderModule; 2],
) -> Outcome<vk::Pipeline> {
    let stage = |stage, module, name| {
        vk::PipelineShaderStageCreateInfo::default()
            .stage(stage)
            .module(module)
            .name(name)
    };
    let stages = [
        stage(vk::ShaderStageFlags::VERTEX, vertex, design.entries[0]),
        stage(vk::ShaderStageFlags::FRAGMENT, fragment, design.entries[1]),
    ];
    let strides = [vk::VertexInputBindingDescription::default().stride(size_of::<Vertex>() as u32)];
    let attributes = [
        (vk::Format::R32G32B32_SFLOAT, offset_of!(Vertex, at)),
        (vk::Format::R32G32_SFLOAT, offset_of!(Vertex, uv)),
        (vk::Format::R8G8B8A8_UNORM, offset_of!(Vertex, color)),
        (vk::Format::R16G16_UINT, offset_of!(Vertex, layer)),
    ];
    let mut location = 0..;
    let attributes = attributes.map(|(format, offset)| {
        vk::VertexInputAttributeDescription::default()
            .location(location.next().unwrap_or(0))
            .format(format)
            .offset(offset as u32)
    });
    let mut input = vk::PipelineVertexInputStateCreateInfo::default();
    if design.vertices {
        input = input
            .vertex_binding_descriptions(&strides)
            .vertex_attribute_descriptions(&attributes);
    }
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.);
    let samples = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let colors = [blending(design.blend)];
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
        .layout(design.layout)
        .render_pass(design.pass);
    // SAFETY: The shaders have these entry points, and the state needs no
    // optional features.
    unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
        .map(|pipelines| pipelines[0])
        .map_err(|(_, e)| e)
}

/// One submission and what it needs while the GPU works on it.
#[derive(Default)]
struct Flight {
    upload: Buffer,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    /// Signaled unless the GPU is working on this.
    fence: vk::Fence,
}

/// An image to draw to.
#[derive(Default)]
struct Canvas {
    image: Image,
    pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
}

impl Canvas {
    fn create(
        &mut self,
        device: &Device,
        heaps: &Heaps,
        format: vk::Format,
        size: [usize; 2],
        usage: vk::ImageUsageFlags,
    ) -> Outcome<()> {
        let usage = usage | vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED;
        self.image = Image::new(device, heaps, format, size, usage)?;
        self.pass = render_pass(device, format, vk::AttachmentLoadOp::LOAD)?;
        self.framebuffer = framebuffer(device, self.pass, self.image.view, self.image.size)?;
        Ok(())
    }

    /// Draw to an area of it from now on.
    fn begin(&self, device: &Device, command: vk::CommandBuffer, area: vk::Rect2D) {
        self.image.prepare(device, command, State::DRAWN);
        let size = self.image.size;
        // SAFETY: The command buffer is recording outside a render pass, and
        // callers keep the area within the image.
        unsafe { begin_pass(device, command, self.pass, self.framebuffer, size, area) };
    }

    /// The GPU must be done with it.
    fn release(self, device: &Device) {
        // SAFETY: The caller has retired all use. Null handles are allowed.
        unsafe {
            device.destroy_framebuffer(self.framebuffer, None);
            device.destroy_render_pass(self.pass, None);
        }
        self.image.release(device);
    }
}

/// An image that only some games need, and the set to sample it with.
type Extra = Option<(Image, vk::DescriptorSet)>;

/// Scaled VRAM, the display's surface and everything that draws them.
#[derive(Default)]
struct Scene {
    shift: u32,
    heaps: Heaps,
    surface: Canvas,
    woven: Canvas,
    pages: Image,
    dither: Image,
    /// Parts of the surface that draws read.
    kept: Extra,
    video: Extra,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    sets: vk::DescriptorPool,
    /// Has the surface as its image.
    set: vk::DescriptorSet,
    layout: vk::PipelineLayout,
    pipelines: BTreeMap<(Variant, Blend), vk::Pipeline>,
    flights: [Flight; FLIGHTS],
    /// The flight that has waited the longest.
    next: usize,
}

const STAGES: vk::ShaderStageFlags = vk::ShaderStageFlags::from_raw(
    vk::ShaderStageFlags::VERTEX.as_raw() | vk::ShaderStageFlags::FRAGMENT.as_raw(),
);

impl Scene {
    fn new(context: &VkContext, shift: u32) -> Outcome<Self> {
        let mut scene = Self {
            shift,
            heaps: heaps(context),
            ..Self::default()
        };
        match scene.create(context) {
            Ok(()) => Ok(scene),
            // The session ends. Leave to the device what it may still use.
            Err(HUNG) => Err(HUNG),
            Err(e) => {
                scene.release(context.device());
                Err(e)
            }
        }
    }

    fn create(&mut self, context: &VkContext) -> Outcome<()> {
        use vk::ImageUsageFlags as Usage;
        let device = context.device();
        let scaled = |size: [usize; 2]| size.map(|v| v << self.shift);
        let (surface, woven) = (scaled([1024, 512]), scaled([STRIDE, MAX_ROWS]));
        let heaps = &self.heaps;
        let from = Usage::TRANSFER_SRC;
        self.surface.create(device, heaps, COLORS, surface, from)?;
        self.woven
            .create(device, heaps, DISPLAY, woven, Usage::TRANSFER_DST)?;
        let usage = Usage::SAMPLED | Usage::TRANSFER_DST;
        let layers = Some(LAYERS);
        self.pages = Image::layered(device, heaps, COLORS, [PAGE; 2], layers, usage)?;
        self.dither = Image::new(device, heaps, vk::Format::R8_UNORM, [4; 2], usage)?;

        // Nearest texels, and coordinates that repeat.
        let info = vk::SamplerCreateInfo::default();
        // SAFETY: Plain creation.
        self.sampler = unsafe { device.create_sampler(&info, None)? };
        let image = vk::DescriptorType::SAMPLED_IMAGE;
        let bindings = [
            (binding::PAGES, image),
            (binding::IMAGE, image),
            (binding::DITHER, image),
            (binding::SAMPLER, vk::DescriptorType::SAMPLER),
        ];
        self.set_layout = set_layout(device, &bindings)?;
        // One for the surface and each extra image.
        self.sets = descriptor_pool(device, 3, 9, 3)?;
        self.set = self.set_with(device, self.surface.image.view)?;
        self.layout = pipeline_layout(device, self.set_layout, STAGES, size_of::<Start>())?;
        for (variant, blend) in common() {
            self.pipeline(device, variant, blend)?;
        }

        let signaled = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);
        for flight in &mut self.flights {
            (flight.pool, flight.command) = command_pool(context)?;
            // SAFETY: Plain creation.
            flight.fence = unsafe { device.create_fence(&signaled, None)? };
        }
        self.fill(context)
    }

    /// Give images the contents that never change.
    fn fill(&self, context: &VkContext) -> Outcome<()> {
        let device = context.device();
        let white = [u16::MAX; PAGE * PAGE];
        let size = size_of_val(&white) + 16;
        let usage = vk::BufferUsageFlags::TRANSFER_SRC;
        let mut buffer = Buffer::new(device, &self.heaps, size as u64, usage)?;
        let mut upload = Upload::new(buffer.room());
        let (white, dither) = (upload.push(&white), upload.push(&dither()));
        let result = finish(context, |command| {
            let from = buffer.handle;
            for (image, start) in [(&self.pages, white), (&self.dither, dither)] {
                image.write(device, command, from, &[rows(start, image.size)]);
                image.prepare(device, command, State::SAMPLED);
            }
            // The first pictures may show lines that nothing has drawn yet.
            let woven = &self.woven.image;
            woven.prepare(device, command, State::WRITTEN);
            let black = vk::ClearColorValue {
                float32: [0., 0., 0., 1.],
            };
            // SAFETY: The command buffer is recording outside a render pass,
            // and the image has this layout.
            unsafe {
                let layout = State::WRITTEN.0;
                device.cmd_clear_color_image(command, woven.handle, layout, &black, &[Image::ALL]);
            }
            woven.prepare(device, command, State::SAMPLED);
        });
        if result != Err(HUNG) {
            buffer.release(device);
        }
        result
    }

    /// A new set with this image.
    fn set_with(&self, device: &Device, image: vk::ImageView) -> Outcome<vk::DescriptorSet> {
        let set = descriptor_set(device, self.sets, self.set_layout)?;
        let images = [
            (binding::PAGES, self.pages.view),
            (binding::IMAGE, image),
            (binding::DITHER, self.dither.view),
        ];
        write_images(device, set, &images);
        let sampler = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(binding::SAMPLER)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .image_info(&sampler);
        // SAFETY: The set is new, and its layout has this binding.
        unsafe { device.update_descriptor_sets(&[write], &[]) };
        Ok(set)
    }

    fn pipeline(
        &mut self,
        device: &Device,
        variant: Variant,
        blend: Blend,
    ) -> Outcome<vk::Pipeline> {
        if let Some(&pipeline) = self.pipelines.get(&(variant, blend)) {
            return Ok(pipeline);
        }
        let display = matches!(variant.kind, Kind::Surface | Kind::Video);
        let canvas = if display { &self.woven } else { &self.surface };
        let design = Design {
            shaders: modules(variant),
            entries: [c"main"; 2],
            vertices: true,
            blend,
            layout: self.layout,
            pass: canvas.pass,
        };
        let pipeline = pipeline(device, &design)?;
        self.pipelines.insert((variant, blend), pipeline);
        Ok(pipeline)
    }

    /// The GPU must be done with all of it.
    fn release(self, device: &Device) {
        for flight in self.flights {
            flight.upload.release(device);
            // SAFETY: The caller has retired all use. Null handles are allowed.
            unsafe {
                device.destroy_fence(flight.fence, None);
                device.destroy_command_pool(flight.pool, None);
            }
        }
        // SAFETY: As above.
        unsafe {
            for pipeline in self.pipelines.into_values() {
                device.destroy_pipeline(pipeline, None);
            }
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_pool(self.sets, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_sampler(self.sampler, None);
        }
        for canvas in [self.surface, self.woven] {
            canvas.release(device);
        }
        let extra = [self.kept, self.video].into_iter().flatten();
        for image in extra
            .map(|(image, _)| image)
            .chain([self.pages, self.dither])
        {
            image.release(device);
        }
    }

    /// Make room for these batches, and prepare all that can fail.
    fn reserve(&mut self, device: &Device, batches: &[Batch]) -> Outcome<()> {
        let size: usize = batches.iter().map(Placed::size).sum();
        // SAFETY: This is our fence. It is signaled or submitted.
        unsafe { device.wait_for_fences(&[self.flights[self.next].fence], true, TIMEOUT)? };
        if size as u64 > self.flights[self.next].upload.size {
            let size = size.next_power_of_two().max(1 << 20) as u64;
            let usage = vk::BufferUsageFlags::VERTEX_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC;
            let upload = &mut self.flights[self.next].upload;
            upload.grow(device, &self.heaps, size, usage)?;
        }
        if self.kept.is_none() && batches.iter().any(|b| !b.kept.is_empty()) {
            let size = [1024, 512].map(|v| v << self.shift);
            self.kept = Some(self.extra(device, COLORS, size)?);
        }
        if self.video.is_none() && batches.iter().any(|b| !b.video.is_empty()) {
            self.video = Some(self.extra(device, DISPLAY, [STRIDE, 2 * MAX_ROWS])?);
        }
        let steps = batches.iter().flat_map(|batch| steps(&batch.draws));
        for (_, variant, blend) in steps.filter(|(_, variant, _)| variant.skip) {
            self.pipeline(device, variant, blend)?;
        }
        Ok(())
    }

    fn extra(
        &self,
        device: &Device,
        format: vk::Format,
        size: [usize; 2],
    ) -> Outcome<(Image, vk::DescriptorSet)> {
        let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST;
        let image = Image::new(device, &self.heaps, format, size, usage)?;
        match self.set_with(device, image.view) {
            Ok(set) => Ok((image, set)),
            Err(e) => {
                image.release(device);
                Err(e)
            }
        }
    }

    /// The GPU must have room for them: see [`Self::reserve`].
    fn submit(&mut self, context: &VkContext, batches: &[Batch]) -> Result<(), GraphicsError> {
        let device = context.device();
        let mut upload = Upload::new(self.flights[self.next].upload.room());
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
            self.record(device, flight, batch, placed)?;
        }
        // The frontend shows it next.
        let display = &self.woven.image;
        display.prepare(device, flight.command, State::SAMPLED);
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

    fn record(
        &self,
        device: &Device,
        flight: &Flight,
        batch: &Batch,
        placed: &Placed,
    ) -> Result<(), GraphicsError> {
        let (command, from) = (flight.command, flight.upload.handle);
        if !batch.uploads.list.is_empty() {
            let uploads = batch.uploads.list.iter().map(|upload| {
                let [x, y, width, height] = upload.area.map(|v| v as u32);
                rows(placed.texels + 2 * upload.start as u64, [width, height])
                    .image_subresource(layer(upload.layer.into()))
                    .image_offset(offset(x as i32, y as i32))
            });
            let uploads: Vec<_> = uploads.collect();
            self.pages.write(device, command, from, &uploads);
            self.pages.prepare(device, command, State::SAMPLED);
        }
        if let Some((video, _)) = self.video.as_ref().filter(|_| !batch.video.is_empty()) {
            let size = [STRIDE, batch.video.len() / STRIDE].map(|v| v as u32);
            video.write(device, command, from, &[rows(placed.video, size)]);
            video.prepare(device, command, State::SAMPLED);
        }
        self.show(device, flight, batch, placed)?;
        self.keep(device, command, &batch.kept);
        self.draw(device, flight, batch, placed)
    }

    /// Draw displayed lines.
    fn show(
        &self,
        device: &Device,
        flight: &Flight,
        batch: &Batch,
        placed: &Placed,
    ) -> Result<(), GraphicsError> {
        let command = flight.command;
        let corners = batch.shows.iter().flatten().map(|v| v.at.map(|v| v as i32));
        let area = corners.map(|[x, y, _]| [x, y, x, y]).reduce(union);
        let Some(area) = area else {
            return Ok(());
        };
        self.surface.image.prepare(device, command, State::SAMPLED);
        self.woven.begin(device, command, rect(area));
        let video = self.video.as_ref().map(|(_, set)| *set);
        let parts = [(Kind::Surface, Some(self.set)), (Kind::Video, video)];
        for (((kind, set), vertices), &start) in
            parts.into_iter().zip(&batch.shows).zip(&placed.shows)
        {
            if vertices.is_empty() {
                continue;
            }
            let set = set.ok_or("no image for video")?;
            self.bind(device, command, (Variant::new(kind), Blend::Off), set)?;
            self.constants(device, command, &self.woven, None);
            // SAFETY: The pass has begun, and the buffer has these vertices.
            unsafe {
                device.cmd_set_scissor(command, 0, &[rect(area)]);
                device.cmd_bind_vertex_buffers(command, 0, &[flight.upload.handle], &[start]);
                device.cmd_draw(command, vertices.len() as u32, 1, 0, 0);
            }
        }
        // SAFETY: As above.
        unsafe { device.cmd_end_render_pass(command) };
        Ok(())
    }

    /// Copy the parts of the surface that a batch's draws read.
    fn keep(&self, device: &Device, command: vk::CommandBuffer, mut areas: &[Rect]) {
        let Some((kept, _)) = &self.kept else {
            return;
        };
        let surface = &self.surface.image;
        while !areas.is_empty() {
            let (now, later) = areas.split_at(apart(areas));
            areas = later;
            let copies = now.iter().map(|area| {
                let [x, y, width, height] = area.map(|v| v << self.shift);
                vk::ImageCopy::default()
                    .src_subresource(LAYER)
                    .dst_subresource(LAYER)
                    .src_offset(offset(x, y))
                    .dst_offset(offset(x, y))
                    .extent(extent([width, height].map(|v| v as u32)))
            });
            let copies: Vec<_> = copies.collect();
            surface.prepare(device, command, State::READ);
            kept.prepare(device, command, State::WRITTEN);
            let (from, to) = (State::READ.0, State::WRITTEN.0);
            // SAFETY: The command buffer is recording outside a render pass.
            // Both images have these layouts and the same format and size.
            // The areas lie within them and do not overlap.
            unsafe {
                device.cmd_copy_image(command, surface.handle, from, kept.handle, to, &copies);
            }
            kept.prepare(device, command, State::SAMPLED);
        }
    }

    fn draw(
        &self,
        device: &Device,
        flight: &Flight,
        batch: &Batch,
        placed: &Placed,
    ) -> Result<(), GraphicsError> {
        let command = flight.command;
        let visible = batch.draws.iter().map(Draw::visible).filter(some);
        let Some(area) = visible.reduce(union) else {
            return Ok(());
        };
        self.surface.begin(device, command, rect(area));
        // SAFETY: The buffer has the batch's vertices from there on.
        unsafe {
            let start = [placed.vertices];
            device.cmd_bind_vertex_buffers(command, 0, &[flight.upload.handle], &start);
        }
        let mut bound = None;
        let mut skip = None;
        let mut scissor = None;
        for (draw, variant, blend) in steps(&batch.draws) {
            let area = draw.visible();
            if !some(&area) {
                continue;
            }
            if scissor.replace(area) != Some(area) {
                // SAFETY: The area lies within the image.
                unsafe { device.cmd_set_scissor(command, 0, &[rect(area)]) };
            }
            let wanted = (variant, blend);
            if bound.replace(wanted) != Some(wanted) {
                let set = match (variant.kind, &self.kept) {
                    (Kind::Kept | Kind::Careful, Some((_, set))) => *set,
                    (Kind::Kept | Kind::Careful, None) => return Err("nothing kept".into()),
                    _ => self.set,
                };
                self.bind(device, command, wanted, set)?;
            }
            if skip.replace(draw.skip) != Some(draw.skip) {
                self.constants(device, command, &self.surface, draw.skip);
            }
            // SAFETY: The pass has begun, and the batch has these vertices.
            unsafe { device.cmd_draw(command, draw.count as u32, 1, draw.first as u32, 0) };
        }
        // SAFETY: As above.
        unsafe { device.cmd_end_render_pass(command) };
        Ok(())
    }

    fn bind(
        &self,
        device: &Device,
        command: vk::CommandBuffer,
        wanted: (Variant, Blend),
        set: vk::DescriptorSet,
    ) -> Result<(), GraphicsError> {
        let pipeline = *self.pipelines.get(&wanted).ok_or("a pipeline is missing")?;
        let point = vk::PipelineBindPoint::GRAPHICS;
        // SAFETY: The command buffer is recording, and the set has the layout
        // that all of these pipelines share.
        unsafe {
            device.cmd_bind_pipeline(command, point, pipeline);
            device.cmd_bind_descriptor_sets(command, point, self.layout, 0, &[set], &[]);
        }
        Ok(())
    }

    fn constants(
        &self,
        device: &Device,
        command: vk::CommandBuffer,
        canvas: &Canvas,
        skip: Option<u32>,
    ) {
        let start = Start {
            to_clip: canvas.image.size.map(|v| 2. / v as f32),
            skip: [1 << self.shift, skip.unwrap_or(0) as i32],
            dither_scale: dither_scale(self.shift),
        };
        let start = bytemuck::bytes_of(&start);
        // SAFETY: The command buffer is recording, and the layout has room for
        // these in both stages.
        unsafe { device.cmd_push_constants(command, self.layout, STAGES, 0, start) };
    }
}

/// Every pipeline to create in advance.
fn common() -> BTreeSet<(Variant, Blend)> {
    let blends = |variant: Variant| match variant.kind {
        Kind::Opaque if !variant.dither => &[Blend::Off, Blend::Checked, Blend::Mask][..],
        Kind::Opaque | Kind::Kept => &[Blend::Off, Blend::Checked],
        Kind::Blended => &[Blend::Weighted, Blend::Add, Blend::Subtract],
        Kind::Mixed => &[Blend::Weighted],
        _ => &[Blend::Off],
    };
    Variant::common()
        .flat_map(|variant| blends(variant).iter().map(move |&b| (variant, b)))
        .collect()
}

/// The shaders of both stages.
fn modules(variant: Variant) -> [&'static [u8]; 2] {
    let definitions: Vec<_> = variant.definitions().collect();
    let find = |list: &[(&str, &'static [u8])], name: &str| {
        let found = list.iter().find(|(definitions, _)| *definitions == name);
        found.expect("build.rs compiles every variant").1
    };
    let image = definitions.first().filter(|name| **name == "IMAGE");
    [
        find(shaders::VERTEX, image.unwrap_or(&"")),
        find(shaders::FRAGMENT, &definitions.join(" ")),
    ]
}

fn some(&[x0, y0, x1, y1]: &[i32; 4]) -> bool {
    x0 < x1 && y0 < y1
}

fn union(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

/// From left, top, right, bottom.
fn rect([x0, y0, x1, y1]: [i32; 4]) -> vk::Rect2D {
    vk::Rect2D {
        offset: vk::Offset2D { x: x0, y: y0 },
        extent: vk::Extent2D {
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        },
    }
}

/// How many of these areas, from the first, do not overlap each other.
fn apart(areas: &[Rect]) -> usize {
    let overlap = |a: &Rect, b: &Rect| {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    };
    let clear = |&i: &usize| areas[..i].iter().all(|a| !overlap(a, &areas[i]));
    (0..areas.len()).take_while(clear).count()
}

/// A picture for the frontend.
enum Shown<'a> {
    Scene {
        woven: &'a Image,
        x: u32,
        size: [usize; 2],
    },
    /// Drawn by software. Tightly packed XRGB8888.
    Pixels(&'a [u32], [usize; 2]),
}

/// One of the frontend's images and what we need to draw to it.
struct Target {
    id: Generation,
    size: [u32; 2],
    framebuffer: vk::Framebuffer,
    sets: vk::DescriptorPool,
    set: vk::DescriptorSet,
    /// What the set has.
    bound: vk::ImageView,
    upload: Buffer,
    pixels: Option<Image>,
}

/// Fills the frontend's image with a part of another.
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
        // We draw every pixel. Do not load old ones, which matters to tiled
        // GPUs.
        self.pass = render_pass(device, FORMAT, vk::AttachmentLoadOp::DONT_CARE)?;
        self.set = set_layout(device, &[(0, vk::DescriptorType::SAMPLED_IMAGE)])?;
        let stage = vk::ShaderStageFlags::FRAGMENT;
        self.layout = pipeline_layout(device, self.set, stage, 16)?;
        let design = Design {
            shaders: [shaders::CORNER, shaders::PRESENT],
            entries: [c"corner", c"present"],
            vertices: false,
            blend: Blend::Off,
            layout: self.layout,
            pass: self.pass,
        };
        self.pipeline = pipeline(device, &design)?;
        Ok(())
    }

    /// Images that the targets refer to are about to go away.
    fn forget(&mut self) {
        for target in self.targets.values_mut() {
            target.bound = vk::ImageView::null();
        }
    }

    /// The target for this frame. The host has retired its last use.
    fn target(&mut self, frame: &VkFrame<'_>) -> Outcome<&mut Target> {
        let device = frame.device();
        let current = self.targets.get(&frame.slot());
        if current.is_none_or(|target| target.id != frame.target_id()) {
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
            id: frame.target_id(),
            size: frame.extent().into(),
            framebuffer: vk::Framebuffer::null(),
            sets: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            bound: vk::ImageView::null(),
            upload: Buffer::default(),
            pixels: None,
        };
        let result = (|| {
            target.sets = descriptor_pool(device, 1, 1, 0)?;
            target.set = descriptor_set(device, target.sets, self.set)?;
            target.framebuffer = framebuffer(device, self.pass, frame.view(), target.size)?;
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
        let (view, x) = match *shown {
            Shown::Scene { woven, x, .. } => (woven.view, x),
            Shown::Pixels(pixels, _) => {
                let view = target.upload(device, frame.command(), &heaps, pixels)?;
                (view, 0)
            }
        };
        if target.bound != view {
            write_images(device, target.set, &[(0, view)]);
            target.bound = view;
        }
        let (framebuffer, set) = (target.framebuffer, target.set);
        self.record(frame, framebuffer, set, [x, height, 0, 0]);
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
        let point = vk::PipelineBindPoint::GRAPHICS;
        let stage = vk::ShaderStageFlags::FRAGMENT;
        // SAFETY: The host is recording this command buffer outside a render
        // pass, and its image has the layout that the pass expects.
        unsafe {
            begin_pass(
                device,
                command,
                self.pass,
                framebuffer,
                [width, height],
                area,
            );
            device.cmd_bind_pipeline(command, point, self.pipeline);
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
    /// Have the frame start by copying these to an image.
    fn upload(
        &mut self,
        device: &Device,
        command: vk::CommandBuffer,
        heaps: &Heaps,
        pixels: &[u32],
    ) -> Outcome<vk::ImageView> {
        let usage = vk::BufferUsageFlags::TRANSFER_SRC;
        let size = size_of_val(pixels) as u64;
        self.upload.grow(device, heaps, size, usage)?;
        let start = Upload::new(self.upload.room()).push(pixels);
        let image = match &mut self.pixels {
            Some(image) => image,
            empty => {
                let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST;
                let size = self.size.map(|v| v as usize);
                empty.insert(Image::new(device, heaps, XRGB, size, usage)?)
            }
        };
        // The frontend may have dropped the frame that used it last.
        image.state.set(State::NEW);
        image.write(
            device,
            command,
            self.upload.handle,
            &[rows(start, self.size)],
        );
        image.prepare(device, command, State::SAMPLED);
        Ok(image.view)
    }

    fn release(self, device: &Device) {
        // SAFETY: The caller has retired all use. Null handles are allowed.
        unsafe {
            device.destroy_framebuffer(self.framebuffer, None);
            device.destroy_descriptor_pool(self.sets, None);
        }
        self.upload.release(device);
        if let Some(image) = self.pixels {
            image.release(device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::enhanced::scene::Merge;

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
    fn only_memory_of_the_gpu_counts() {
        let mut heaps = memory(&[], 1 << 30);
        assert_eq!(local_memory(&heaps), 1 << 30);
        heaps.memory_heap_count = 2;
        heaps.memory_heaps[1].size = 8 << 30;
        assert_eq!(local_memory(&heaps), 1 << 30);
        assert_eq!(local_memory(&Heaps::default()), 0);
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

    #[test]
    fn there_is_a_shader_for_everything_that_scenes_need() {
        let merges = [Merge::Opaque, Merge::Checked, Merge::Mixed, Merge::Careful];
        let modes = (0..4).flat_map(|mode| [Merge::Blended(mode), Merge::Split(mode)]);
        let copies = [Merge::Kept, Merge::KeptChecked];
        let ready = common();
        for merge in merges.into_iter().chain(modes).chain(copies) {
            // The last draw makes the others leave masks for it.
            let draws = [merge, Merge::Checked].map(Draw::merging);
            for (_, variant, blend) in steps(&draws) {
                assert!(ready.contains(&(variant, blend)), "{merge:?}");
            }
        }
        for (variant, _) in ready {
            for skip in [false, variant.kind < Kind::Kept] {
                modules(Variant { skip, ..variant });
            }
        }
    }

    #[test]
    fn copies_that_overlap_wait_for_each_other() {
        assert_eq!(apart(&[]), 0);
        assert_eq!(apart(&[[0, 0, 8, 8], [8, 0, 8, 8], [0, 8, 16, 8]]), 3);
        assert_eq!(apart(&[[0, 0, 8, 8], [8, 0, 8, 8], [7, 7, 2, 2]]), 2);
    }
}

//! Draws on the frontend's OpenGL ES 3.0 context what scene.rs has recorded.
//!
//! The frontend shares its context with us: put back what we change. Nothing
//! frees resources on `Drop`, because the context may already be gone by then.
use super::hardware::{Drawer, Limits, open_largest};
use super::pages::{LAYERS, PAGE};
use super::passes::{Blend, Kind, Variant, dither, dither_scale, steps};
use super::scene::{Batch, Draw, Vertex};
use super::{MAX_ROWS, Picture, STRIDE, pack};
use crate::gpu::Gpu;
use glow::HasContext;
use retroflux_graphics::gles::{GlesContext, GlesFrame, glow};
use retroflux_sdk::{Generation, GlesRequirements, GlesVersion, GraphicsError, Renderer};
use std::collections::BTreeMap;

/// Vertex buffers to use in turn. If one is still in use, the driver
/// replaces it or waits.
const BUFFERS: usize = 3;

const SCENE: &str = include_str!("scene.glsl");
const PRESENT: [&str; 2] = [
    include_str!(concat!(env!("OUT_DIR"), "/corner.glsl")),
    include_str!(concat!(env!("OUT_DIR"), "/present_flipped.glsl")),
];

/// Texture units.
mod unit {
    pub const PAGES: u32 = 0;
    pub const IMAGE: u32 = 1;
    pub const DITHER: u32 = 2;
    pub const COUNT: usize = 3;
}

fn limits(gl: &glow::Context) -> Limits {
    Limits {
        // SAFETY: The context is current.
        image_size: unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) } as u32,
        image_bytes: u64::MAX,
        memory: system_memory(),
    }
}

/// OpenGL ES does not tell how much memory the GPU has. With few exceptions
/// it shares the system's.
#[cfg(target_os = "linux")]
fn system_memory() -> u64 {
    let info = rustix::system::sysinfo();
    info.totalram as u64 * u64::from(info.mem_unit)
}

#[cfg(not(target_os = "linux"))]
fn system_memory() -> u64 {
    u64::MAX
}

pub(crate) struct Gles {
    id: Generation,
    limits: Limits,
    present: Present,
    scene: Option<Scene>,
    /// The device has run out of memory at this scale.
    too_large: Option<u32>,
}

impl Drawer for (&mut Gles, &GlesContext) {
    fn id(&self) -> Generation {
        self.0.id
    }

    fn open(&mut self, wanted: u32) -> Result<Option<u32>, GraphicsError> {
        let (gles, gl) = (&mut *self.0, self.1.gl());
        gles.id = Generation::new();
        if let Some(scene) = gles.scene.take() {
            // The driver keeps what frames in progress still show.
            scene.release(gl);
        }
        let opened = open_largest(wanted, |shift| {
            let obstacle = if gles.too_large.is_some_and(|largest| shift >= largest) {
                Some("it has too little memory")
            } else {
                gles.limits.obstacle(shift)
            };
            match obstacle {
                Some(obstacle) => Ok(Err(obstacle.to_owned())),
                None => Ok(with_state(gl, || Scene::new(gl, shift))),
            }
        })?;
        Ok(opened.map(|(shift, scene)| {
            gles.scene = Some(scene);
            shift
        }))
    }

    fn submit(&mut self, recorded: &mut super::scene::Scene) -> Result<bool, GraphicsError> {
        let (gles, gl) = (&mut *self.0, self.1.gl());
        let scene = gles.scene.as_mut().ok_or("no PlayStation renderer")?;
        let room =
            recorded.ready().is_empty() || with_state(gl, || scene.submit(gl, recorded.ready()))?;
        if room {
            recorded.drawn();
        } else {
            gles.too_large = Some(scene.shift);
            gles.id = Generation::new();
        }
        Ok(room)
    }

    fn limits(&self) -> &Limits {
        &self.0.limits
    }

    #[cfg(test)]
    fn describe(&self) -> String {
        // SAFETY: The context is current.
        let [version, name] = [glow::VERSION, glow::RENDERER]
            .map(|name| unsafe { self.1.gl().get_parameter_string(name) });
        format!("{version}, {name}, {:?}", self.0.limits)
    }

    #[cfg(test)]
    fn use_up_memory(&mut self) {
        self.0.scene.as_mut().unwrap().full = true;
    }

    #[cfg(test)]
    fn limits_mut(&mut self) -> &mut Limits {
        &mut self.0.limits
    }

    #[cfg(test)]
    fn finish(&self) {
        // SAFETY: The context is current.
        unsafe { self.1.gl().finish() };
    }

    #[cfg(test)]
    fn surface(&self) -> Vec<u16> {
        let gl = self.1.gl();
        let surface = &self.0.scene.as_ref().unwrap().surface;
        let [width, height] = surface.texture.size;
        let mut pixels = vec![0_u16; width * height];
        // SAFETY: The context is current. The pixels fill the slice.
        unsafe {
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, surface.target);
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            let mut bytes = vec![0_u8; 4 * pixels.len()];
            let [width, height] = [width, height].map(|v| v as i32);
            let out = glow::PixelPackData::Slice(Some(&mut bytes));
            gl.read_pixels(0, 0, width, height, glow::RGBA, glow::UNSIGNED_BYTE, out);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            for (pixel, &[r, g, b, a]) in pixels.iter_mut().zip(bytes.as_chunks().0) {
                let [r, g, b] = [r, g, b].map(|c| u16::from(c) >> 3);
                *pixel = r | g << 5 | b << 10 | u16::from(a >> 7) << 15;
            }
        }
        pixels
    }
}

impl Renderer<GlesContext, Gpu> for Gles {
    const REQUIREMENTS: GlesRequirements = GlesRequirements::new(GlesVersion::Es30);

    fn create(context: &GlesContext) -> Result<Self, GraphicsError> {
        let gl = context.gl();
        Ok(Self {
            id: Generation::new(),
            limits: limits(gl),
            present: Present::new(gl)?,
            scene: None,
            too_large: None,
        })
    }

    fn render(&mut self, frame: GlesFrame<'_>, gpu: &Gpu) -> Result<(), GraphicsError> {
        let picture = gpu.picture();
        let (Picture::Pixels(_, width, height, _)
        | Picture::Hardware(super::Shot { width, height, .. })) = picture;
        let (columns, rows) = frame.extent();
        if [width, height] != [columns as usize, rows as usize] {
            return Err("PlayStation picture and frame differ in size".into());
        }
        let gl = frame.gl();
        with_state(gl, || {
            let (texture, x) = match picture {
                Picture::Hardware(shot) => {
                    let scene = self
                        .scene
                        .as_ref()
                        .filter(|_| gpu.renderer() == Some(self.id))
                        .ok_or("PlayStation picture is on another renderer")?;
                    (scene.woven.texture.handle, shot.x)
                }
                Picture::Pixels(pixels, .., stride) => {
                    let pixels = pack(pixels, [width, height], stride);
                    self.present.upload(gl, &pixels, [width, height])?;
                    (self.present.pixels.handle, 0)
                }
            };
            self.present.draw(&frame, texture, x);
            Ok(())
        })
    }

    fn destroy(self, context: &GlesContext) {
        if let Some(scene) = self.scene {
            scene.release(context.gl());
        }
        self.present.release(context.gl());
    }
}

/// Do something that changes state, then put back what the frontend had.
fn with_state<T>(gl: &glow::Context, run: impl FnOnce() -> T) -> T {
    const SWITCHES: [u32; 9] = [
        glow::BLEND,
        glow::CULL_FACE,
        glow::DEPTH_TEST,
        glow::DITHER,
        glow::RASTERIZER_DISCARD,
        glow::SAMPLE_ALPHA_TO_COVERAGE,
        glow::SAMPLE_COVERAGE,
        glow::SCISSOR_TEST,
        glow::STENCIL_TEST,
    ];
    // How to read pixels from memory, with what suits tightly packed ones.
    const UNPACK: [(u32, i32); 4] = [
        (glow::UNPACK_ALIGNMENT, 4),
        (glow::UNPACK_ROW_LENGTH, 0),
        (glow::UNPACK_SKIP_ROWS, 0),
        (glow::UNPACK_SKIP_PIXELS, 0),
    ];
    const BLEND: [u32; 6] = [
        glow::BLEND_SRC_RGB,
        glow::BLEND_DST_RGB,
        glow::BLEND_SRC_ALPHA,
        glow::BLEND_DST_ALPHA,
        glow::BLEND_EQUATION_RGB,
        glow::BLEND_EQUATION_ALPHA,
    ];
    // SAFETY: The context is current and has at least version 3.0, with all of
    // this state. Names that were bound are still valid afterwards, since
    // `run` deletes only our own.
    unsafe {
        let program = gl.get_parameter_program(glow::CURRENT_PROGRAM);
        let vertices = gl.get_parameter_vertex_array(glow::VERTEX_ARRAY_BINDING);
        let target = gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING);
        let source = gl.get_parameter_framebuffer(glow::READ_FRAMEBUFFER_BINDING);
        let buffer = gl.get_parameter_buffer(glow::ARRAY_BUFFER_BINDING);
        let blend = BLEND.map(|name| gl.get_parameter_i32(name) as u32);
        let mut tint = [0.; 4];
        gl.get_parameter_f32_slice(glow::BLEND_COLOR, &mut tint);
        let unpack = gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING);
        let layout = UNPACK.map(|(name, _)| gl.get_parameter_i32(name));
        let unit = gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32;
        let textures: [_; unit::COUNT] = std::array::from_fn(|i| {
            gl.active_texture(glow::TEXTURE0 + i as u32);
            let bound = (
                gl.get_parameter_texture(glow::TEXTURE_BINDING_2D),
                gl.get_parameter_texture(glow::TEXTURE_BINDING_2D_ARRAY),
                gl.get_parameter_sampler(glow::SAMPLER_BINDING),
            );
            gl.bind_sampler(i as u32, None);
            bound
        });
        gl.active_texture(glow::TEXTURE0);
        let [mut viewport, mut scissor] = [[0; 4]; 2];
        gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
        gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor);
        let [r, g, b, a] = gl.get_parameter_bool_array::<4>(glow::COLOR_WRITEMASK);
        let on = SWITCHES.map(|switch| gl.is_enabled(switch));

        for switch in SWITCHES {
            gl.disable(switch);
        }
        gl.color_mask(true, true, true, true);
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
        for (name, value) in UNPACK {
            gl.pixel_store_i32(name, value);
        }

        let result = run();

        for (switch, on) in SWITCHES.into_iter().zip(on) {
            if on {
                gl.enable(switch);
            } else {
                gl.disable(switch);
            }
        }
        gl.color_mask(r, g, b, a);
        let [x, y, width, height] = viewport;
        gl.viewport(x, y, width, height);
        let [x, y, width, height] = scissor;
        gl.scissor(x, y, width, height);
        let [from, to, from_alpha, to_alpha, equation, equation_alpha] = blend;
        gl.blend_func_separate(from, to, from_alpha, to_alpha);
        gl.blend_equation_separate(equation, equation_alpha);
        let [r, g, b, a] = tint;
        gl.blend_color(r, g, b, a);
        for (i, (texture, array, sampler)) in (0..).zip(textures) {
            gl.active_texture(glow::TEXTURE0 + i);
            gl.bind_texture(glow::TEXTURE_2D, texture);
            gl.bind_texture(glow::TEXTURE_2D_ARRAY, array);
            gl.bind_sampler(i, sampler);
        }
        gl.active_texture(unit);
        for ((name, _), value) in UNPACK.into_iter().zip(layout) {
            gl.pixel_store_i32(name, value);
        }
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, unpack);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, target);
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, source);
        gl.bind_vertex_array(vertices);
        gl.bind_buffer(glow::ARRAY_BUFFER, buffer);
        gl.use_program(program);
        if cfg!(test) {
            assert_eq!(gl.get_error(), glow::NO_ERROR);
        }
        result
    }
}

/// Do something, and return the error that it causes. This forgets earlier ones,
/// so not for use within itself.
fn checked<T>(gl: &glow::Context, run: impl FnOnce() -> T) -> Result<T, u32> {
    // SAFETY: The context is current.
    unsafe {
        // Forget errors of others. A lost context reports them without end.
        for _ in 0..16 {
            if gl.get_error() == glow::NO_ERROR {
                break;
            }
        }
        let result = run();
        match gl.get_error() {
            glow::NO_ERROR => Ok(result),
            error => Err(error),
        }
    }
}

fn describe(error: u32) -> String {
    match error {
        glow::OUT_OF_MEMORY => "it is out of memory".into(),
        _ => format!("OpenGL ES error {error:#x}"),
    }
}

/// An image of one level.
#[derive(Default)]
struct Texture {
    handle: Option<glow::Texture>,
    size: [usize; 2],
}

impl Texture {
    /// Leaves it bound.
    fn new(gl: &glow::Context, format: u32, size: [usize; 2]) -> Result<Self, String> {
        // SAFETY: The context is current.
        let handle = Some(unsafe { gl.create_texture()? });
        let texture = Self { handle, size };
        let [width, height] = size.map(|v| v as i32);
        // SAFETY: As above. A size that is too large only causes an error.
        let allocated = checked(gl, || unsafe {
            gl.bind_texture(glow::TEXTURE_2D, handle);
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, format, width, height);
            for name in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, name, glow::NEAREST as i32);
            }
        });
        if let Err(e) = allocated {
            texture.release(gl);
            return Err(describe(e));
        }
        Ok(texture)
    }

    fn release(self, gl: &glow::Context) {
        if let Some(texture) = self.handle {
            // SAFETY: The context is current and the texture is ours.
            unsafe { gl.delete_texture(texture) };
        }
    }
}

/// Linked shaders and where their `start` is.
#[derive(Default)]
struct Program {
    handle: Option<glow::Program>,
    start: Option<glow::UniformLocation>,
}

impl Program {
    /// `start` has a name for each stage.
    fn new(gl: &glow::Context, stages: &[(u32, &str)], start: &str) -> Result<Self, String> {
        // SAFETY: The context is current. Shaders are no longer needed once
        // the program is linked.
        unsafe {
            let handle = gl.create_program()?;
            let mut program = Self {
                handle: Some(handle),
                start: None,
            };
            let linked = stages
                .iter()
                .try_for_each(|&(stage, source)| {
                    let shader = gl.create_shader(stage)?;
                    gl.shader_source(shader, source);
                    gl.compile_shader(shader);
                    let compiled = gl.get_shader_compile_status(shader);
                    let log = if compiled {
                        String::new()
                    } else {
                        gl.get_shader_info_log(shader)
                    };
                    gl.attach_shader(handle, shader);
                    gl.delete_shader(shader);
                    compiled.then_some(()).ok_or(log)
                })
                .and_then(|()| {
                    gl.link_program(handle);
                    let linked = gl.get_program_link_status(handle);
                    linked
                        .then_some(())
                        .ok_or_else(|| gl.get_program_info_log(handle))
                });
            if let Err(log) = linked {
                program.release(gl);
                return Err(format!("it rejects a shader: {log}"));
            }
            program.start = gl.get_uniform_location(handle, start);
            Ok(program)
        }
    }

    fn bind(&self, gl: &glow::Context, [x, y, z, w]: [u32; 4]) {
        // SAFETY: The context is current, and the location is this program's.
        unsafe {
            gl.use_program(self.handle);
            gl.uniform_4_u32(self.start.as_ref(), x, y, z, w);
        }
    }

    fn release(self, gl: &glow::Context) {
        if let Some(program) = self.handle {
            // SAFETY: The context is current and the program is ours.
            unsafe { gl.delete_program(program) };
        }
    }
}

/// An image to draw to.
#[derive(Default)]
struct Canvas {
    texture: Texture,
    target: Option<glow::Framebuffer>,
}

impl Canvas {
    fn new(gl: &glow::Context, format: u32, size: [usize; 2]) -> Result<Self, String> {
        let texture = Texture::new(gl, format, size)?;
        // SAFETY: The context is current.
        let target = match unsafe { gl.create_framebuffer() } {
            Ok(target) => Some(target),
            Err(e) => {
                texture.release(gl);
                return Err(e);
            }
        };
        let canvas = Self { texture, target };
        // SAFETY: As above. Both objects are live.
        let status = unsafe {
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, target);
            let handle = canvas.texture.handle;
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                handle,
                0,
            );
            gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER)
        };
        if status != glow::FRAMEBUFFER_COMPLETE {
            canvas.release(gl);
            return Err(format!("it cannot draw to an image: {status:#x}"));
        }
        Ok(canvas)
    }

    fn release(self, gl: &glow::Context) {
        if let Some(target) = self.target {
            // SAFETY: The context is current and the framebuffer is ours.
            unsafe { gl.delete_framebuffer(target) };
        }
        self.texture.release(gl);
    }
}

fn set_blend(gl: &glow::Context, blend: Blend) {
    // SAFETY: The context is current.
    unsafe {
        let color = blend != Blend::Mask;
        gl.color_mask(color, color, color, true);
        if matches!(blend, Blend::Off | Blend::Mask) {
            return gl.disable(glow::BLEND);
        }
        gl.enable(glow::BLEND);
        let equation = if blend == Blend::Subtract {
            glow::FUNC_REVERSE_SUBTRACT
        } else {
            glow::FUNC_ADD
        };
        gl.blend_equation_separate(equation, glow::FUNC_ADD);
        let (from, to) = match blend {
            Blend::Checked => (glow::ONE_MINUS_DST_ALPHA, glow::DST_ALPHA),
            Blend::Weighted => (glow::ONE, glow::SRC_ALPHA),
            Blend::Off | Blend::Mask | Blend::Add | Blend::Subtract => (glow::ONE, glow::ONE),
        };
        if blend == Blend::Checked {
            gl.blend_func(from, to);
        } else {
            gl.blend_func_separate(from, to, glow::ONE, glow::ZERO);
        }
    }
}
/// Scaled VRAM, the display's surface and everything that draws them.
#[derive(Default)]
struct Scene {
    shift: u32,
    programs: BTreeMap<Variant, Program>,
    surface: Canvas,
    /// Parts of the surface that draws read, from the first such draw on.
    kept: Canvas,
    woven: Canvas,
    pages: Option<glow::Texture>,
    dither: Texture,
    video: Texture,
    vertices: [Option<(glow::Buffer, glow::VertexArray)>; BUFFERS],
    room: [usize; BUFFERS],
    /// The buffer that was used the longest ago.
    next: usize,
    /// For tests: there is no more memory.
    full: bool,
}

/// What the last draw of a batch has set, to change only what differs.
#[derive(Default)]
struct Applied {
    program: Option<(Variant, Option<u32>)>,
    blend: Option<Blend>,
    scissor: Option<[i32; 4]>,
}

impl Scene {
    fn new(gl: &glow::Context, shift: u32) -> Result<Self, String> {
        let mut scene = Self {
            shift,
            ..Self::default()
        };
        if let Err(e) = scene.create(gl) {
            scene.release(gl);
            return Err(e);
        }
        Ok(scene)
    }

    fn create(&mut self, gl: &glow::Context) -> Result<(), String> {
        let scaled = |size: [usize; 2]| size.map(|v| v << self.shift);
        self.surface = Canvas::new(gl, glow::RGB5_A1, scaled([1024, 512]))?;
        self.woven = Canvas::new(gl, glow::RGBA8, scaled([STRIDE, MAX_ROWS]))?;
        // SAFETY: The context is current. Each image gets as many pixels as it
        // has. Sizes are within what version 3.0 guarantees.
        unsafe {
            // The first pictures may show lines that nothing has drawn yet.
            gl.clear_buffer_f32_slice(glow::COLOR, 0, &[0., 0., 0., 1.]);
            let pages = gl.create_texture()?;
            self.pages = Some(pages);
            checked(gl, || {
                const ARRAY: u32 = glow::TEXTURE_2D_ARRAY;
                gl.bind_texture(ARRAY, self.pages);
                let [side, layers] = [PAGE, LAYERS].map(|v| v as i32);
                gl.tex_storage_3d(ARRAY, 1, glow::RGB5_A1, side, side, layers);
                for name in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(ARRAY, name, glow::NEAREST as i32);
                }
                for name in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                    gl.tex_parameter_i32(ARRAY, name, glow::REPEAT as i32);
                }
                write_page(gl, 0, [0, 0, PAGE, PAGE], &[u16::MAX; PAGE * PAGE]);
            })
            .map_err(describe)?;
            self.dither = Texture::new(gl, glow::R8, [4, 4])?;
            for name in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, name, glow::REPEAT as i32);
            }
            let pixels = glow::PixelUnpackData::Slice(Some(&dither()));
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                4,
                4,
                glow::RED,
                glow::UNSIGNED_BYTE,
                pixels,
            );
            for vertices in &mut self.vertices {
                *vertices = Some(vertex_array(gl)?);
            }
        }
        for variant in Variant::common() {
            self.program(gl, variant)?;
        }
        Ok(())
    }

    fn release(self, gl: &glow::Context) {
        for program in self.programs.into_values() {
            program.release(gl);
        }
        for canvas in [self.surface, self.kept, self.woven] {
            canvas.release(gl);
        }
        let pages = Texture {
            handle: self.pages,
            size: [0; 2],
        };
        for texture in [pages, self.dither, self.video] {
            texture.release(gl);
        }
        for (buffer, array) in self.vertices.into_iter().flatten() {
            // SAFETY: The context is current and these are ours.
            unsafe {
                gl.delete_vertex_array(array);
                gl.delete_buffer(buffer);
            }
        }
    }

    /// Leaves the program in use.
    fn program(&mut self, gl: &glow::Context, variant: Variant) -> Result<&Program, String> {
        if !self.programs.contains_key(&variant) {
            let definitions = variant.definitions();
            let definitions = definitions.map(|name| format!("#define {name}\n"));
            let head = format!("#version 300 es\n{}", definitions.collect::<String>());
            let vertex = format!("{head}#define VERTEX\n{SCENE}");
            let fragment = format!("{head}{SCENE}");
            let stages = [
                (glow::VERTEX_SHADER, &vertex[..]),
                (glow::FRAGMENT_SHADER, &fragment[..]),
            ];
            let program = Program::new(gl, &stages, "skip")?;
            let canvas = match variant.kind {
                Kind::Surface | Kind::Video => [STRIDE, MAX_ROWS],
                _ => [1024, 512],
            };
            let [x, y] = canvas.map(|v| 2. / (v << self.shift) as f32);
            // SAFETY: The context is current. Programs lack the uniforms that
            // their variant does not use, and setting those does nothing.
            unsafe {
                gl.use_program(program.handle);
                let handle = program.handle.ok_or("no program")?;
                let at = |name| gl.get_uniform_location(handle, name);
                gl.uniform_2_f32(at("to_clip").as_ref(), x, y);
                for (name, unit) in [
                    ("pages", unit::PAGES),
                    ("image", unit::IMAGE),
                    ("dither", unit::DITHER),
                ] {
                    gl.uniform_1_i32(at(name).as_ref(), unit as i32);
                }
                let scale = dither_scale(self.shift);
                gl.uniform_1_f32(at("dither_scale").as_ref(), scale);
            }
            self.programs.insert(variant, program);
        }
        let program = &self.programs[&variant];
        // SAFETY: The context is current and the program linked.
        unsafe { gl.use_program(program.handle) };
        Ok(program)
    }

    /// Draw these batches. Returns false if there is no memory for them, and
    /// then the surface is of no more use.
    fn submit(&mut self, gl: &glow::Context, batches: &[Batch]) -> Result<bool, String> {
        if self.full {
            return Ok(false);
        }
        if self.allocate(gl, batches).is_err() {
            return Ok(false);
        }
        let drawn = checked(gl, || {
            // SAFETY: The context is current.
            unsafe {
                gl.active_texture(glow::TEXTURE0 + unit::DITHER);
                gl.bind_texture(glow::TEXTURE_2D, self.dither.handle);
                gl.active_texture(glow::TEXTURE0 + unit::PAGES);
                gl.bind_texture(glow::TEXTURE_2D_ARRAY, self.pages);
                gl.enable(glow::SCISSOR_TEST);
            }
            let mut first = self.upload(gl, batches);
            for (i, batch) in batches.iter().enumerate() {
                self.record(gl, batch, &mut first)?;
                // Drivers go on with the same pass if nothing ends it. A copy
                // of the surface does.
                if batches.get(i + 1).is_some_and(|next| next.kept.is_empty()) {
                    // SAFETY: The context is current.
                    unsafe { gl.flush() };
                }
            }
            Ok::<_, String>(())
        });
        self.next = (self.next + 1) % BUFFERS;
        match drawn {
            Ok(result) => result.map(|()| true),
            Err(glow::OUT_OF_MEMORY) => Ok(false),
            Err(e) => Err(describe(e)),
        }
    }

    /// Create the images that only some games need. Others like them exist
    /// already, so these can only fail for lack of memory.
    fn allocate(&mut self, gl: &glow::Context, batches: &[Batch]) -> Result<(), String> {
        if self.kept.target.is_none() && batches.iter().any(|b| !b.kept.is_empty()) {
            self.kept = Canvas::new(gl, glow::RGB5_A1, self.surface.texture.size)?;
        }
        if self.video.handle.is_none() && batches.iter().any(|b| !b.video.is_empty()) {
            self.video = Texture::new(gl, glow::RGBA8, [STRIDE, 2 * MAX_ROWS])?;
        }
        Ok(())
    }

    /// Write all vertices to a buffer, in the order that [`Self::record`] uses
    /// them, and return the first.
    fn upload(&mut self, gl: &glow::Context, batches: &[Batch]) -> i32 {
        const ARRAY: u32 = glow::ARRAY_BUFFER;
        let parts = || {
            batches
                .iter()
                .flat_map(|b| b.shows.iter().chain([&b.vertices]))
                .map(|part| bytemuck::cast_slice::<Vertex, u8>(part))
        };
        let size: usize = parts().map(<[u8]>::len).sum();
        let Some((buffer, array)) = self.vertices[self.next] else {
            return 0;
        };
        let room = &mut self.room[self.next];
        // SAFETY: The context is current. All parts lie within the buffer.
        unsafe {
            gl.bind_vertex_array(Some(array));
            gl.bind_buffer(ARRAY, Some(buffer));
            // New storage each time: the old may still be in use.
            *room = size.next_power_of_two().max(1 << 16).max(*room);
            gl.buffer_data_size(ARRAY, *room as i32, glow::STREAM_DRAW);
            let mut at = 0;
            for part in parts().filter(|part| !part.is_empty()) {
                gl.buffer_sub_data_u8_slice(ARRAY, at, part);
                at += part.len() as i32;
            }
        }
        0
    }

    fn record(&mut self, gl: &glow::Context, batch: &Batch, first: &mut i32) -> Result<(), String> {
        // SAFETY: The context is current with `self.pages` bound. Uploads lie
        // within a page and have their pixels.
        unsafe {
            for upload in &batch.uploads.list {
                let [_, _, w, h] = upload.area;
                let pixels = &batch.uploads.pixels[upload.start..][..w * h];
                write_page(gl, upload.layer, upload.area, pixels);
            }
        }
        self.show(gl, batch, first)?;
        self.keep(gl, batch);
        if batch.draws.is_empty() {
            return Ok(());
        }
        self.target(gl, false);
        let mut state = Applied::default();
        for step in steps(&batch.draws) {
            self.draw(gl, step, *first, &mut state)?;
        }
        *first += batch.vertices.len() as i32;
        set_blend(gl, Blend::Off);
        Ok(())
    }

    /// Draw to the surface or to the display's from now on.
    fn target(&self, gl: &glow::Context, woven: bool) {
        let canvas = if woven { &self.woven } else { &self.surface };
        let [width, height] = canvas.texture.size.map(|v| v as i32);
        // SAFETY: The context is current.
        unsafe {
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, canvas.target);
            gl.viewport(0, 0, width, height);
        }
    }

    fn image(gl: &glow::Context, texture: &Texture) {
        // SAFETY: The context is current.
        unsafe {
            gl.active_texture(glow::TEXTURE0 + unit::IMAGE);
            gl.bind_texture(glow::TEXTURE_2D, texture.handle);
            gl.active_texture(glow::TEXTURE0 + unit::PAGES);
        }
    }

    fn draw(
        &mut self,
        gl: &glow::Context,
        (draw, variant, blend): (&Draw, Variant, Blend),
        first: i32,
        state: &mut Applied,
    ) -> Result<(), String> {
        let area = draw.visible();
        // SAFETY: The context is current.
        unsafe {
            if state.scissor != Some(area) {
                let [x0, y0, x1, y1] = area;
                gl.scissor(x0, y0, x1 - x0, y1 - y0);
                state.scissor = Some(area);
            }
        }
        if state.program != Some((variant, draw.skip)) {
            let rows = 1 << self.shift;
            let start = self.program(gl, variant)?.start;
            if let Some(parity) = draw.skip {
                // SAFETY: The context is current with this program in use.
                unsafe { gl.uniform_2_i32(start.as_ref(), rows, parity as i32) };
            }
            state.program = Some((variant, draw.skip));
        }
        if state.blend != Some(blend) {
            set_blend(gl, blend);
            state.blend = Some(blend);
        }
        let first = first + draw.first as i32;
        // SAFETY: The context is current and the buffer has these vertices.
        unsafe { gl.draw_arrays(glow::TRIANGLES, first, draw.count as i32) };
        Ok(())
    }

    /// Copy what this batch's draws read of the surface.
    fn keep(&self, gl: &glow::Context, batch: &Batch) {
        if batch.kept.is_empty() {
            return;
        }
        // SAFETY: The context is current. Areas lie within both images.
        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, self.surface.target);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, self.kept.target);
            for &[x, y, w, h] in &batch.kept {
                let [x0, y0, x1, y1] = [x, y, x + w, y + h].map(|v| v << self.shift);
                gl.blit_framebuffer(
                    x0,
                    y0,
                    x1,
                    y1,
                    x0,
                    y0,
                    x1,
                    y1,
                    glow::COLOR_BUFFER_BIT,
                    glow::NEAREST,
                );
            }
            gl.enable(glow::SCISSOR_TEST);
        }
        Self::image(gl, &self.kept.texture);
    }

    /// Draw displayed lines.
    fn show(&mut self, gl: &glow::Context, batch: &Batch, first: &mut i32) -> Result<(), String> {
        if batch.shows.iter().all(Vec::is_empty) {
            return Ok(());
        }
        self.target(gl, true);
        if !batch.video.is_empty() {
            self.upload_video(gl, &batch.video);
        }
        for (kind, vertices) in [Kind::Surface, Kind::Video].into_iter().zip(&batch.shows) {
            if vertices.is_empty() {
                continue;
            }
            self.program(gl, Variant::new(kind))?;
            Self::image(
                gl,
                if kind == Kind::Video {
                    &self.video
                } else {
                    &self.surface.texture
                },
            );
            let edge = |i: usize, end: bool| {
                let values = vertices.iter().map(|v| v.at[i] as i32);
                if end { values.max() } else { values.min() }.unwrap_or(0)
            };
            let [x, y] = [0, 1].map(|i| edge(i, false));
            let [right, bottom] = [0, 1].map(|i| edge(i, true));
            let count = vertices.len() as i32;
            // SAFETY: The context is current and the buffer has these vertices.
            unsafe {
                gl.scissor(x, y, right - x, bottom - y);
                gl.draw_arrays(glow::TRIANGLES, *first, count);
            }
            *first += count;
        }
        Ok(())
    }

    /// Rows of XRGB8888.
    fn upload_video(&self, gl: &glow::Context, pixels: &[u32]) {
        Self::image(gl, &self.video);
        let rows = (pixels.len() / STRIDE) as i32;
        // SAFETY: The context is current. A batch shows no row twice, so the
        // image has room for all, and the slice has these pixels.
        unsafe {
            gl.active_texture(glow::TEXTURE0 + unit::IMAGE);
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                STRIDE as i32,
                rows,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(bytemuck::cast_slice(pixels))),
            );
            gl.active_texture(glow::TEXTURE0 + unit::PAGES);
        }
    }
}

/// Write texels to a part of a layer.
///
/// # Safety
///
/// The context must be current, with the pages bound and the area in them.
unsafe fn write_page(gl: &glow::Context, layer: u16, area: [usize; 4], pixels: &[u16]) {
    let [x, y, width, height] = area.map(|v| v as i32);
    assert_eq!(pixels.len(), area[2] * area[3]);
    // SAFETY: See above. The slice has as many pixels as the area.
    unsafe {
        gl.tex_sub_image_3d(
            glow::TEXTURE_2D_ARRAY,
            0,
            x,
            y,
            layer.into(),
            width,
            height,
            1,
            glow::RGBA,
            glow::UNSIGNED_SHORT_5_5_5_1,
            glow::PixelUnpackData::Slice(Some(bytemuck::cast_slice(pixels))),
        );
    }
}

/// An empty buffer and how to read [`Vertex`] from it.
fn vertex_array(gl: &glow::Context) -> Result<(glow::Buffer, glow::VertexArray), String> {
    // SAFETY: The context is current. Offsets are those of `Vertex`.
    unsafe {
        let buffer = gl.create_buffer()?;
        let array = match gl.create_vertex_array() {
            Ok(array) => array,
            Err(e) => {
                gl.delete_buffer(buffer);
                return Err(e);
            }
        };
        gl.bind_vertex_array(Some(array));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
        let stride = size_of::<Vertex>() as i32;
        for (at, count, kind, normalized, offset) in [
            (0, 3, glow::FLOAT, false, std::mem::offset_of!(Vertex, at)),
            (1, 2, glow::FLOAT, false, std::mem::offset_of!(Vertex, uv)),
            (
                2,
                4,
                glow::UNSIGNED_BYTE,
                true,
                std::mem::offset_of!(Vertex, color),
            ),
        ] {
            gl.enable_vertex_attrib_array(at);
            gl.vertex_attrib_pointer_f32(at, count, kind, normalized, stride, offset as i32);
        }
        gl.enable_vertex_attrib_array(3);
        let offset = std::mem::offset_of!(Vertex, layer) as i32;
        gl.vertex_attrib_pointer_i32(3, 2, glow::UNSIGNED_SHORT, stride, offset);
        Ok((buffer, array))
    }
}

/// Fills the frontend's framebuffer with a part of a texture.
#[derive(Default)]
struct Present {
    program: Program,
    vertices: Option<glow::VertexArray>,
    /// What software has drawn.
    pixels: Texture,
}

impl Present {
    fn new(gl: &glow::Context) -> Result<Self, String> {
        let stages = [
            (glow::VERTEX_SHADER, PRESENT[0]),
            (glow::FRAGMENT_SHADER, PRESENT[1]),
        ];
        let program = Program::new(gl, &stages, "_immediates_binding_fs")?;
        // SAFETY: The context is current. No attributes: the shader needs none.
        match unsafe { gl.create_vertex_array() } {
            Ok(vertices) => Ok(Self {
                program,
                vertices: Some(vertices),
                pixels: Texture::default(),
            }),
            Err(e) => {
                program.release(gl);
                Err(e)
            }
        }
    }

    /// Tightly packed XRGB8888.
    fn upload(
        &mut self,
        gl: &glow::Context,
        pixels: &[u32],
        size: [usize; 2],
    ) -> Result<(), String> {
        if self.pixels.size != size {
            std::mem::take(&mut self.pixels).release(gl);
            self.pixels = Texture::new(gl, glow::RGBA8, size)?;
            // SAFETY: The context is current and the texture is bound. In
            // memory, blue comes first.
            unsafe {
                let swizzle = [
                    (glow::TEXTURE_SWIZZLE_R, glow::BLUE),
                    (glow::TEXTURE_SWIZZLE_B, glow::RED),
                ];
                for (name, from) in swizzle {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, name, from as i32);
                }
            }
        }
        let [width, height] = size.map(|v| v as i32);
        assert_eq!(pixels.len(), size[0] * size[1]);
        // SAFETY: The context is current, `with_state` has set the layout of
        // tightly packed pixels, and there is one for each of the texture's.
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, self.pixels.handle);
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                width,
                height,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(bytemuck::cast_slice(pixels))),
            );
        }
        Ok(())
    }

    /// Show the texture's rows from the first, and columns from x.
    fn draw(&self, frame: &GlesFrame<'_>, texture: Option<glow::Texture>, x: usize) {
        let gl = frame.gl();
        let (width, height) = frame.extent();
        // SAFETY: The context is current, `with_state` has turned off all that
        // could get in the way, and the target is live. Its earlier contents
        // are unspecified, so tell tiled GPUs not to load them.
        unsafe {
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, frame.framebuffer());
            let color = if frame.framebuffer().is_some() {
                glow::COLOR_ATTACHMENT0
            } else {
                glow::COLOR
            };
            gl.invalidate_framebuffer(glow::DRAW_FRAMEBUFFER, &[color]);
            gl.viewport(0, 0, width as i32, height as i32);
            gl.bind_texture(glow::TEXTURE_2D, texture);
            gl.bind_vertex_array(self.vertices);
            self.program.bind(gl, [x as u32, height, 0, 0]);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
    }

    fn release(self, gl: &glow::Context) {
        self.program.release(gl);
        self.pixels.release(gl);
        if let Some(vertices) = self.vertices {
            // SAFETY: The context is current and the array is ours.
            unsafe { gl.delete_vertex_array(vertices) };
        }
    }
}

/// State that a frontend can leave behind.
#[cfg(test)]
pub(super) mod foreign {
    use super::*;

    /// Change all that could get in the way of our work.
    pub fn upset(gl: &glow::Context) {
        // SAFETY: The context is current. These objects live as long as it does.
        unsafe {
            for switch in [glow::BLEND, glow::CULL_FACE, glow::DEPTH_TEST] {
                gl.enable(switch);
            }
            for switch in [glow::SCISSOR_TEST, glow::STENCIL_TEST, glow::DITHER] {
                gl.enable(switch);
            }
            gl.enable(glow::RASTERIZER_DISCARD);
            gl.enable(glow::SAMPLE_COVERAGE);
            gl.enable(glow::SAMPLE_ALPHA_TO_COVERAGE);
            gl.color_mask(true, false, true, false);
            gl.viewport(1, 2, 3, 4);
            gl.scissor(5, 6, 7, 8);
            gl.blend_func_separate(glow::DST_COLOR, glow::ZERO, glow::ZERO, glow::SRC_COLOR);
            gl.blend_equation_separate(glow::MAX, glow::MIN);
            gl.blend_color(0.25, 0.5, 0.75, 1.);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 8);
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 7);
            gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 1);
            gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 3);
            let buffer = gl.create_buffer().unwrap();
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, Some(buffer));
            let texture = gl.create_texture().unwrap();
            let sampler = gl.create_sampler().unwrap();
            let array = gl.create_texture().unwrap();
            // This needs smaller levels, which our textures do not have.
            let filter = glow::LINEAR_MIPMAP_LINEAR as i32;
            gl.sampler_parameter_i32(sampler, glow::TEXTURE_MIN_FILTER, filter);
            for i in 0..unit::COUNT as u32 {
                gl.active_texture(glow::TEXTURE0 + i);
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(array));
                gl.bind_sampler(i, Some(sampler));
            }
            gl.active_texture(glow::TEXTURE3);
            let vertices = gl.create_vertex_array().unwrap();
            gl.bind_vertex_array(Some(vertices));
            let target = gl.create_framebuffer().unwrap();
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
            let present = Present::new(gl).unwrap();
            gl.use_program(present.program.handle);
        }
    }

    /// What is set and bound.
    pub fn state(gl: &glow::Context) -> Vec<i32> {
        const VALUES: [u32; 26] = [
            glow::BLEND,
            glow::CULL_FACE,
            glow::DEPTH_TEST,
            glow::SCISSOR_TEST,
            glow::STENCIL_TEST,
            glow::DITHER,
            glow::RASTERIZER_DISCARD,
            glow::SAMPLE_COVERAGE,
            glow::SAMPLE_ALPHA_TO_COVERAGE,
            glow::UNPACK_ALIGNMENT,
            glow::UNPACK_ROW_LENGTH,
            glow::UNPACK_SKIP_ROWS,
            glow::UNPACK_SKIP_PIXELS,
            glow::PIXEL_UNPACK_BUFFER_BINDING,
            glow::ACTIVE_TEXTURE,
            glow::VERTEX_ARRAY_BINDING,
            glow::CURRENT_PROGRAM,
            glow::DRAW_FRAMEBUFFER_BINDING,
            glow::READ_FRAMEBUFFER_BINDING,
            glow::ARRAY_BUFFER_BINDING,
            glow::BLEND_SRC_RGB,
            glow::BLEND_DST_RGB,
            glow::BLEND_SRC_ALPHA,
            glow::BLEND_DST_ALPHA,
            glow::BLEND_EQUATION_RGB,
            glow::BLEND_EQUATION_ALPHA,
        ];
        // SAFETY: The context is current. These have one or four values.
        unsafe {
            let mut state = VALUES.map(|name| gl.get_parameter_i32(name)).to_vec();
            for name in [glow::VIEWPORT, glow::SCISSOR_BOX, glow::COLOR_WRITEMASK] {
                let mut values = [0; 4];
                gl.get_parameter_i32_slice(name, &mut values);
                state.extend(values);
            }
            let unit = gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32;
            for i in 0..unit::COUNT as u32 {
                gl.active_texture(glow::TEXTURE0 + i);
                state.push(gl.get_parameter_i32(glow::TEXTURE_BINDING_2D));
                state.push(gl.get_parameter_i32(glow::TEXTURE_BINDING_2D_ARRAY));
                state.push(gl.get_parameter_i32(glow::SAMPLER_BINDING));
            }
            let mut tint = [0.; 4];
            gl.get_parameter_f32_slice(glow::BLEND_COLOR, &mut tint);
            state.extend(tint.map(|v| v.to_bits() as i32));
            gl.active_texture(unit);
            state
        }
    }
}

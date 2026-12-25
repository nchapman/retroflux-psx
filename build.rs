//! Compiles the GPU renderer's shaders, if it is part of the build.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "hardware")]
    shaders::compile();
}

#[cfg(feature = "hardware")]
mod shaders {
    use naga::ShaderStage::{Compute, Fragment, Vertex};
    use naga::back::pipeline_constants::process_overrides;
    use naga::back::spv;
    use naga::proc::{BoundsCheckPolicies, BoundsCheckPolicy};
    use naga::valid::{Capabilities, ModuleInfo, ValidationFlags, Validator};
    use naga::{Module, ShaderStage};
    use std::path::PathBuf;
    use std::{env, fs};

    const SOURCE: &str = "src/gpu/enhanced/hardware.wgsl";
    const SHIFTS: u32 = 4;

    /// Write a SPIR-V module for each entry point, and for each scale if the
    /// scale matters to it.
    pub fn compile() {
        println!("cargo:rerun-if-changed={SOURCE}");
        let source = fs::read_to_string(SOURCE).unwrap();
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&source)));
        let info = Validator::new(ValidationFlags::all(), Capabilities::IMMEDIATES)
            .validate(&module)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&source)));
        let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
        let write = |name: String, stage, entry, shift| {
            let bytes: Vec<u8> = translate(&module, &info, stage, entry, shift)
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            fs::write(out.join(name + ".spv"), bytes).unwrap();
        };
        for entry in ["draw", "keep", "show"] {
            for shift in 0..SHIFTS {
                write(format!("{entry}{shift}"), Compute, entry, shift);
            }
        }
        write("corner".into(), Vertex, "corner", 0);
        write("present".into(), Fragment, "present", 0);
    }

    fn translate(
        module: &Module,
        info: &ModuleInfo,
        stage: ShaderStage,
        entry: &str,
        shift: u32,
    ) -> Vec<u32> {
        let constants = [("SHIFT".to_owned(), f64::from(shift))]
            .into_iter()
            .collect();
        let (module, info) =
            process_overrides(module, info, Some((stage, entry)), &constants).unwrap();
        let options = spv::Options {
            lang_version: (1, 0),
            flags: spv::WriterFlags::empty(),
            // All that Vulkan 1.0 has without optional features.
            capabilities: Some([spv::Capability::Shader].into_iter().collect()),
            bounds_check_policies: BoundsCheckPolicies {
                index: BoundsCheckPolicy::Restrict,
                buffer: BoundsCheckPolicy::Restrict,
                ..Default::default()
            },
            ..Default::default()
        };
        let pipeline = spv::PipelineOptions {
            shader_stage: stage,
            entry_point: entry.to_owned(),
        };
        without_extension(&spv::write_vec(&module, &info, &options, Some(&pipeline)).unwrap())
    }

    /// Declare storage buffers as Vulkan 1.0 does. The storage class that naga
    /// uses needs an extension there. We have no uniform buffers to confuse
    /// them with.
    fn without_extension(words: &[u32]) -> Vec<u32> {
        const EXTENSION: u32 = 10;
        const TYPE_POINTER: u32 = 32;
        const VARIABLE: u32 = 59;
        const DECORATE: u32 = 71;
        const UNIFORM: u32 = 2;
        const STORAGE_BUFFER: u32 = 12;
        const BLOCK: u32 = 2;
        const BUFFER_BLOCK: u32 = 3;
        const NAME: &[u8] = b"SPV_KHR_storage_buffer_storage_class\0";

        let (header, mut rest) = words.split_at(5);
        let mut instructions = Vec::new();
        while let Some(&first) = rest.first() {
            let (instruction, others) = rest.split_at((first >> 16) as usize);
            instructions.push(instruction.to_vec());
            rest = others;
        }
        instructions.retain(|i| {
            let bytes: Vec<u8> = i[1..].iter().flat_map(|w| w.to_le_bytes()).collect();
            i[0] & 0xffff != EXTENSION || !bytes.starts_with(NAME)
        });
        // A pointer has its result, class and pointee. Collect every pointee,
        // though only the structures of whole buffers have the decoration.
        let mut buffers = Vec::new();
        for i in &mut instructions {
            match i[0] & 0xffff {
                TYPE_POINTER if i[2] == STORAGE_BUFFER => {
                    i[2] = UNIFORM;
                    buffers.push(i[3]);
                }
                VARIABLE if i[3] == STORAGE_BUFFER => i[3] = UNIFORM,
                _ => (),
            }
        }
        for i in &mut instructions {
            if i[0] & 0xffff == DECORATE && i[2] == BLOCK && buffers.contains(&i[1]) {
                i[2] = BUFFER_BLOCK;
            }
        }
        [header.to_vec(), instructions.concat()].concat()
    }
}

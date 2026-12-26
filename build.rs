//! Compiles the GPU renderers' shaders, if they are part of the build.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "hardware")]
    shaders::compile();
}

#[cfg(feature = "hardware")]
mod shaders {
    use naga::ShaderStage::{Fragment, Vertex};
    use naga::back::{glsl, spv};
    use naga::compact::{KeepUnused, compact};
    use naga::proc::BoundsCheckPolicies;
    use naga::valid::{Capabilities, ModuleInfo, ValidationFlags, Validator};
    use naga::{Module, ShaderStage};
    use std::path::PathBuf;
    use std::{env, fs};

    const SCENE: &str = "src/gpu/enhanced/scene.glsl";
    const PRESENT: &str = "src/gpu/enhanced/present.wgsl";

    fn output(name: &str) -> PathBuf {
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(name)
    }

    pub fn compile() {
        scene();
        present();
    }

    /// Compile scene.glsl for Vulkan. OpenGL ES drivers take it as it is. The
    /// result is a list of definitions and their module, for each stage.
    fn scene() {
        println!("cargo:rerun-if-changed={SCENE}");
        let source = format!("#version 450\n{}", fs::read_to_string(SCENE).unwrap());
        let modules = |name: &str, stage, variants: Vec<String>| {
            let mut list = format!("pub const {name}: &[(&str, &[u8])] = &[");
            for (i, definitions) in variants.iter().enumerate() {
                let mut options = naga::front::glsl::Options::from(stage);
                let vertex = (stage == Vertex).then_some("VERTEX");
                for name in definitions
                    .split_whitespace()
                    .chain(["VULKAN"])
                    .chain(vertex)
                {
                    options.defines.insert(name.into(), String::new());
                }
                let mut module = naga::front::glsl::Frontend::default()
                    .parse(&options, &source)
                    .unwrap_or_else(|e| panic!("{definitions}: {}", e.emit_to_string(&source)));
                // Not every device has the types that the frontend adds.
                compact(&mut module, KeepUnused::No);
                let info = validate(&module, &source);
                let file = output(&format!("{name}{i}.spv"));
                fs::write(&file, spirv(&module, &info, stage, "main")).unwrap();
                list += &format!("({definitions:?}, include_bytes!({file:?})),\n");
            }
            list + "];\n"
        };
        let vertex = modules("VERTEX", Vertex, vec!["".into(), "IMAGE".into()]);
        let fragment = modules("FRAGMENT", Fragment, fragments());
        fs::write(output("scene.rs"), vertex + &fragment).unwrap();
    }

    /// All that passes.rs can ask for.
    fn fragments() -> Vec<String> {
        let mut variants: Vec<_> = ["IMAGE", "IMAGE SURFACE", "IMAGE VIDEO"]
            .map(String::from)
            .into();
        for kind in ["", "OPAQUE_PART", "MIXED", "BLENDED", "CAREFUL"] {
            for switches in 0..8 {
                let names = ["DITHER", "SOLID", "SKIP"].into_iter().enumerate();
                let names = names.filter(|(bit, _)| switches >> bit & 1 != 0);
                let names: Vec<_> = [kind].into_iter().chain(names.map(|(_, n)| n)).collect();
                variants.push(names.join(" ").trim().into());
            }
        }
        variants
    }

    fn present() {
        println!("cargo:rerun-if-changed={PRESENT}");
        let source = fs::read_to_string(PRESENT).unwrap();
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&source)));
        let info = validate(&module, &source);
        for (stage, entry) in [(Vertex, "corner"), (Fragment, "present")] {
            let bytes = spirv(&module, &info, stage, entry);
            fs::write(output(&format!("{entry}.spv")), bytes).unwrap();
        }
        for (stage, entry) in [(Vertex, "corner"), (Fragment, "present_flipped")] {
            let text = essl(&module, &info, stage, entry);
            fs::write(output(&format!("{entry}.glsl")), text).unwrap();
        }
    }

    fn validate(module: &Module, source: &str) -> ModuleInfo {
        Validator::new(ValidationFlags::all(), Capabilities::IMMEDIATES)
            .validate(module)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(source)))
    }

    fn essl(module: &Module, info: &ModuleInfo, stage: ShaderStage, entry: &str) -> String {
        let options = glsl::Options {
            version: glsl::Version::Embedded {
                version: 300,
                is_webgl: false,
            },
            writer_flags: glsl::WriterFlags::empty(),
            ..Default::default()
        };
        let pipeline = glsl::PipelineOptions {
            shader_stage: stage,
            entry_point: entry.to_owned(),
            multiview: None,
        };
        let policies = BoundsCheckPolicies::default();
        let mut text = String::new();
        glsl::Writer::new(&mut text, module, info, &options, &pipeline, policies)
            .and_then(|mut writer| writer.write())
            .unwrap();
        text
    }

    fn spirv(module: &Module, info: &ModuleInfo, stage: ShaderStage, entry: &str) -> Vec<u8> {
        let options = spv::Options {
            lang_version: (1, 0),
            flags: spv::WriterFlags::empty(),
            // All that Vulkan 1.0 has without optional features.
            capabilities: Some([spv::Capability::Shader].into_iter().collect()),
            ..Default::default()
        };
        let pipeline = spv::PipelineOptions {
            shader_stage: stage,
            entry_point: entry.to_owned(),
        };
        let words = spv::write_vec(module, info, &options, Some(&pipeline)).unwrap();
        words.into_iter().flat_map(u32::to_le_bytes).collect()
    }
}

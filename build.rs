use std::{env, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    // The sampler thread lives inside the library: never unmap it (the Vulkan loader
    // dlclose()s layers when the last instance is destroyed).
    println!("cargo:rustc-cdylib-link-arg=-Wl,-z,nodelete");
    for name in ["overlay.vert", "overlay.frag"] {
        let src = format!("shaders/{name}");
        println!("cargo:rerun-if-changed={src}");
        let status = Command::new("glslangValidator")
            .args(["-V", "--quiet", &src, "-o"])
            .arg(out.join(format!("{name}.spv")))
            .status()
            .expect("glslangValidator not found (package glslang)");
        assert!(status.success(), "failed to compile shader {src}");
    }
}

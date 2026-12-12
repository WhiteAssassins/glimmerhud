use std::{env, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    for name in ["overlay.vert", "overlay.frag"] {
        let src = format!("shaders/{name}");
        println!("cargo:rerun-if-changed={src}");
        let status = Command::new("glslangValidator")
            .args(["-V", "--quiet", &src, "-o"])
            .arg(out.join(format!("{name}.spv")))
            .status()
            .expect("no se encontró glslangValidator (paquete glslang)");
        assert!(status.success(), "falló la compilación del shader {src}");
    }
}

use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // The pinned static Raven SDK leaves these system libraries to its host.
        println!("cargo:rustc-link-lib=winhttp");
        println!("cargo:rustc-link-lib=advapi32");
        if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            embed_icon();
        }
    }
}

fn embed_icon() {
    println!("cargo:rerun-if-changed=assets/gptswap.rc");
    println!("cargo:rerun-if-changed=assets/terminal.ico");
    println!("cargo:rerun-if-env-changed=RC");
    let compiler = env::var_os("RC")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("PATH").and_then(|path| {
                env::split_paths(&path)
                    .map(|dir| dir.join("rc.exe"))
                    .find(|file| file.is_file())
            })
        })
        .or_else(sdk_resource_compiler)
        .expect("Install the Windows SDK or set RC to the path of rc.exe");
    let assets = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("assets");
    let resource = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("gptswap.res");
    let status = Command::new(compiler)
        .current_dir(assets)
        .arg("/nologo")
        .arg("/fo")
        .arg(&resource)
        .arg("gptswap.rc")
        .status()
        .expect("Could not start the Windows resource compiler");
    assert!(status.success(), "Could not embed the GPTSwap icon");
    println!("cargo:rustc-link-arg={}", resource.display());
}

fn sdk_resource_compiler() -> Option<PathBuf> {
    let sdk = PathBuf::from(env::var_os("ProgramFiles(x86)")?).join("Windows Kits/10/bin");
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => "x86",
    };
    fs::read_dir(sdk)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let version: Vec<u32> = entry
                .file_name()
                .to_str()?
                .split('.')
                .map(str::parse)
                .collect::<Result<_, _>>()
                .ok()?;
            let compiler = entry.path().join(arch).join("rc.exe");
            compiler.is_file().then_some((version, compiler))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, compiler)| compiler)
}

use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

const RAVEN: Source = Source {
    name: "raven",
    url: "https://github.com/oscar-soirey/Raven.git",
    revision: "dd4e0aa06095bb30d72ed4a6aa0ac0143b2216b6",
};
const VULKAN: Source = Source {
    name: "vulkan-headers",
    url: "https://github.com/KhronosGroup/Vulkan-Headers.git",
    revision: "b379292b2ab6df5771ba9870d53cf8b2c9295daf",
};

struct Source {
    name: &'static str,
    url: &'static str,
    revision: &'static str,
}

impl Source {
    fn prepare(&self, bundled: &Path, out: &Path) -> io::Result<PathBuf> {
        let bundled = bundled.join(self.name);
        let stamp = bundled.join(".gptswap-revision");
        if stamp.is_file() {
            if fs::read_to_string(&stamp)?.trim() != self.revision {
                return Err(io::Error::other(format!(
                    "Bundled {} does not match revision {}.",
                    self.name, self.revision
                )));
            }
            return Ok(bundled);
        }

        let checkout = out.join(self.name);
        let stamp = checkout.join(".gptswap-revision");
        if fs::read_to_string(&stamp).is_ok_and(|revision| revision.trim() == self.revision) {
            return Ok(checkout);
        }
        fs::create_dir_all(&checkout)?;
        let git = || {
            let mut command = Command::new("git");
            command.current_dir(&checkout);
            command
        };
        run(git().args(["init", "--quiet"]))?;
        run(git().args(["fetch", "--quiet", "--depth", "1", self.url, self.revision]))?;
        run(git().args(["checkout", "--quiet", "--detach", self.revision]))?;
        fs::write(stamp, self.revision)?;
        Ok(checkout)
    }
}

fn run(command: &mut Command) -> io::Result<()> {
    let status = command
        .status()
        .map_err(|error| io::Error::other(format!("Could not start {command:?}: {error}")))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "{command:?} exited with {status}"
        )));
    }
    Ok(())
}

fn main() -> io::Result<()> {
    if env::var("TARGET").as_deref() != Ok("x86_64-pc-windows-msvc") {
        return Err(io::Error::other(
            "GPTSwap requires the x86_64-pc-windows-msvc target.",
        ));
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CMAKE");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let bundled = root.join(".build");
    let raven = RAVEN.prepare(&bundled, &out)?;
    let vulkan = VULKAN.prepare(&bundled, &out)?;
    let native = out.join("native");
    let cmake = env::var_os("CMAKE").unwrap_or_else(|| {
        let portable = bundled.join("tools/cmake-3.31.8-windows-x86_64/bin/cmake.exe");
        if portable.is_file() {
            portable.into_os_string()
        } else {
            "cmake.exe".into()
        }
    });
    run(Command::new(&cmake)
        .arg("-S")
        .arg(&raven)
        .arg("-B")
        .arg(&native)
        .args([
            "-G",
            "Visual Studio 17 2022",
            "-A",
            "x64",
            "-DRAVEN_BUILD_EXAMPLES=OFF",
            "-DRAVEN_BUILD_TOOLS=OFF",
            "-DRAVEN_BUILD_TESTS=OFF",
            "-DRAVEN_BACKEND_VULKAN=ON",
            "-DRAVEN_BUILD_WEB=OFF",
            "-DRAVEN_WITH_STB_IMAGE=OFF",
            "-DRAVEN_WITH_SVG=OFF",
            "-DCMAKE_C_FLAGS_MINSIZEREL=/O1 /Ob1 /DNDEBUG /Gy /Gw",
        ])
        .arg(format!(
            "-DRAVEN_VULKAN_INCLUDE_DIR={}",
            vulkan.join("include").display()
        )))?;
    run(Command::new(&cmake)
        .arg("--build")
        .arg(&native)
        .args(["--config", "MinSizeRel", "--target", "raven", "--parallel"])
        .arg(env::var("NUM_JOBS").unwrap()))?;

    // The upstream bindings are a module so their sibling sys.rs resolves normally.
    let bindings = raven.join("bindings/rust/src/lib.rs");
    fs::write(
        out.join("bindings.rs"),
        format!(
            "#[path = {:?}]\nmod upstream;\npub use upstream::*;\n",
            bindings.to_str().unwrap()
        ),
    )?;
    println!("cargo:rerun-if-changed={}", bindings.display());
    println!(
        "cargo:rerun-if-changed={}",
        bindings.with_file_name("sys.rs").display()
    );
    println!(
        "cargo:rustc-link-search=native={}",
        native.join("MinSizeRel").display()
    );
    println!("cargo:rustc-link-lib=static=raven");
    for library in [
        "user32", "gdi32", "shell32", "comdlg32", "ole32", "winhttp", "advapi32",
    ] {
        println!("cargo:rustc-link-lib={library}");
    }
    Ok(())
}

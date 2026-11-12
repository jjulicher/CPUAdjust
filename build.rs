use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const STANDARD_LIB_DIRS: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu",
    "/lib/x86_64-linux-gnu",
    "/usr/lib64",
    "/lib64",
    "/usr/lib",
    "/lib",
    "/usr/local/lib",
    "/usr/local/lib64",
];

fn has_x11_library(dir: &Path) -> bool {
    dir.join("libX11.so").exists() || dir.join("libX11.a").exists()
}

fn probe_pkg_config_x11() -> bool {
    let pkg_config = env::var("PKG_CONFIG").unwrap_or_else(|_| "pkg-config".to_string());
    let output = match Command::new(&pkg_config)
        .args(["--libs-only-L", "--libs-only-l", "x11"])
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return false,
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut linked_x11 = false;
    for token in stdout.split_whitespace() {
        if let Some(dir) = token.strip_prefix("-L") {
            if !dir.is_empty() {
                println!("cargo:rustc-link-search=native={dir}");
            }
        } else if let Some(lib) = token.strip_prefix("-l") {
            if !lib.is_empty() {
                println!("cargo:rustc-link-lib={lib}");
                if lib == "X11" {
                    linked_x11 = true;
                }
            }
        }
    }
    linked_x11
}

fn collect_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(custom) = env::var("X11_LIB_DIR") {
        if !custom.is_empty() {
            let path = PathBuf::from(&custom);
            println!("cargo:rustc-link-search=native={custom}");
            dirs.push(path);
        }
    }
    if let Ok(lib_path) = env::var("LIBRARY_PATH") {
        for entry in env::split_paths(&lib_path) {
            if !entry.as_os_str().is_empty() {
                dirs.push(entry);
            }
        }
    }
    for &std_dir in STANDARD_LIB_DIRS {
        dirs.push(PathBuf::from(std_dir));
    }
    dirs
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon_64x64.argb");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=X11_LIB_DIR");
    println!("cargo:rerun-if-env-changed=LIBRARY_PATH");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" {
        panic!(
            "cpu-adjust only supports Linux targets (detected CARGO_CFG_TARGET_OS={target_os:?}). \
             Build for a Linux target such as x86_64-unknown-linux-gnu."
        );
    }

    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_arch != "x86_64" {
        println!(
            "cargo:warning=cpu-adjust targets AMD Ryzen 7000 (x86_64) hardware; \
             building for architecture '{target_arch}' is only intended for compile/test checks."
        );
    }

    // Required on older glibc (< 2.34) for dlopen/dlsym used by the optional Cairo text loader.
    println!("cargo:rustc-link-lib=dl");

    let search_dirs = collect_search_dirs();
    if !probe_pkg_config_x11() {
        if let Some(found_dir) = search_dirs.iter().find(|d| has_x11_library(d)) {
            println!("cargo:rustc-link-search=native={}", found_dir.display());
        } else {
            println!(
                "cargo:warning=Could not locate libX11 development library (libX11.so). \
                 Install X11 development headers if linking fails: \
                 Debian/Ubuntu: 'sudo apt install libx11-dev' | \
                 Fedora/RHEL: 'sudo dnf install libX11-devel' | \
                 Arch: 'sudo pacman -S libx11' | \
                 openSUSE: 'sudo zypper install libX11-devel' \
                 (or set X11_LIB_DIR=/path/to/lib)."
            );
        }
        println!("cargo:rustc-link-lib=X11");
    }
}

//! Embed Explorer version information and the tray icon using the Windows SDK.
use std::{env, fs, path::PathBuf, process::Command};

fn resource_compiler() -> PathBuf {
    if let Some(rc) = env::var_os("RC") {
        return rc.into();
    }
    let bin = env::var_os("WindowsSdkDir")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("ProgramFiles(x86)").unwrap()).join("Windows Kits/10")
        })
        .join("bin");
    fs::read_dir(bin)
        .into_iter()
        .flatten()
        .flatten()
        .map(|v| v.path().join("x64/rc.exe"))
        .filter(|p| p.is_file())
        .max()
        .unwrap_or_else(|| "rc.exe".into())
}

// A rounded dark tile with a mint check. ICO frames are bottom-up BGRA DIBs.
fn icon() -> Vec<u8> {
    const SIZES: [u32; 5] = [16, 24, 32, 48, 64];
    let mut file = vec![0, 0, 1, 0, SIZES.len() as u8, 0];
    let mut data = Vec::new();
    for n in SIZES {
        let mask = n.div_ceil(32) * 4 * n;
        let size = 40 + n * n * 4 + mask;
        file.extend([n as u8, n as u8, 0, 0, 1, 0, 32, 0]);
        file.extend(size.to_le_bytes());
        file.extend((6 + 16 * SIZES.len() as u32 + data.len() as u32).to_le_bytes());
        for field in [40, n, 2 * n, 1 | (32 << 16), 0, 4 * n * n, 0, 0, 0, 0] {
            data.extend(field.to_le_bytes());
        }
        for row in (0..n).rev() {
            for col in 0..n {
                let mut coverage = 0;
                let mut mint = 0;
                for sample in 0..16 {
                    let x = (col as f32 + ((sample % 4) as f32 + 0.5) / 4.) / n as f32;
                    let y = (row as f32 + ((sample / 4) as f32 + 0.5) / 4.) / n as f32;
                    let d = (x - x.clamp(0.27, 0.73)).hypot(y - y.clamp(0.27, 0.73));
                    if d <= 0.24 {
                        coverage += 1;
                    }
                    let inside = |ax: f32, ay: f32, dx: f32, dy: f32| {
                        let u =
                            (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0., 1.);
                        (x - ax - u * dx).hypot(y - ay - u * dy) < 0.065
                    };
                    if inside(0.24, 0.51, 0.17, 0.17) || inside(0.41, 0.68, 0.35, -0.36) {
                        mint += 1;
                    }
                }
                let blend = |a: i32, b: i32| (a + (b - a) * mint / 16) as u8;
                data.extend([
                    blend(50, 203),
                    blend(40, 230),
                    blend(28, 168),
                    (coverage * 255 / 16) as u8,
                ]);
            }
        }
        data.resize(data.len() + mask as usize, 0);
    }
    file.extend(data);
    file
}

fn main() {
    println!("cargo:rerun-if-env-changed=RC");
    println!("cargo:rerun-if-env-changed=WindowsSdkDir");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    if env::var("TARGET").unwrap() != "x86_64-pc-windows-msvc" {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let version = env!("CARGO_PKG_VERSION");
    let number = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    fs::write(out.join("app.ico"), icon()).unwrap();
    let compiler = resource_compiler();
    for (bin, name) in [
        ("litelist", "LiteList"),
        ("litelist-cli", "LiteList-CLI"),
        ("litelist-mcp", "LiteList-MCP"),
    ] {
        let rc = format!(
            r#"
1 ICON "app.ico"
1 VERSIONINFO
 FILEVERSION {number}
 PRODUCTVERSION {number}
 FILEOS 0x40004
 FILETYPE 1
BEGIN
 BLOCK "StringFileInfo"
 BEGIN
  BLOCK "040904B0"
  BEGIN
   VALUE "FileDescription", "{name}"
   VALUE "FileVersion", "{version}"
   VALUE "OriginalFilename", "{name}.exe"
   VALUE "ProductName", "LiteList"
   VALUE "ProductVersion", "{version}"
  END
 END
 BLOCK "VarFileInfo"
 BEGIN
  VALUE "Translation", 0x0409, 1200
 END
END"#
        );
        let res = format!("{bin}.res");
        fs::write(out.join("app.rc"), rc).unwrap();
        let status = Command::new(&compiler)
            .current_dir(&out)
            .args(["/nologo", "/fo", &res, "app.rc"])
            .status()
            .expect("Install Windows SDK or set RC to the path of rc.exe");
        assert!(status.success(), "Windows resource compilation failed");
        println!("cargo:rustc-link-arg-bin={bin}={}", out.join(res).display());
    }
}

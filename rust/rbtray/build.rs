//! 把原版 RBTray.ico 编进 exe，资源管理器/任务栏才有图标。
//!
//! 用 Windows SDK 自带的 rc.exe；找不到就跳过（程序仍能跑，窗口和托盘图标
//! 由运行时从同一份 .ico 解析出来）。

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn find_rc(arch: &str) -> Option<PathBuf> {
    let roots = [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ];
    let mut best: Option<(String, PathBuf)> = None;
    for root in roots {
        let Ok(rd) = fs::read_dir(root) else { continue };
        for entry in rd.flatten() {
            let cand = entry.path().join(arch).join("rc.exe");
            if cand.is_file() {
                let ver = entry.file_name().to_string_lossy().to_string();
                let newer = match &best {
                    Some((v, _)) => ver > *v,
                    None => true,
                };
                if newer {
                    best = Some((ver, cand));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico = manifest.join("..").join("..").join("RBTray.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    if !ico.is_file() {
        println!("cargo:warning=no RBTray.ico, skip exe icon");
        return;
    }
    // rc 把反斜杠当转义符，路径统一换正斜杠
    let ico_posix = ico.display().to_string().replace('\\', "/");

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };
    let Some(rc) = find_rc(arch) else {
        println!("cargo:warning=no rc.exe, skip exe icon");
        return;
    };

    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_file = out.join("rbtray.rc");
    let res_file = out.join("rbtray.res");
    let script = format!(
        "1 ICON \"{ico_posix}\"\n\
         1 VERSIONINFO\n\
         FILEVERSION 5,0,1,0\n\
         PRODUCTVERSION 5,0,1,0\n\
         FILEOS 0x4\n\
         FILETYPE 0x1\n\
         BEGIN\n\
         \x20 BLOCK \"StringFileInfo\"\n\
         \x20 BEGIN\n\
         \x20   BLOCK \"080404B0\"\n\
         \x20   BEGIN\n\
         \x20     VALUE \"FileDescription\", \"RBTray - minimize window to tray\"\n\
         \x20     VALUE \"ProductName\", \"RBTray\"\n\
         \x20     VALUE \"OriginalFilename\", \"RBTray.exe\"\n\
         \x20   END\n\
         \x20 END\n\
         END\n"
    );
    if fs::write(&rc_file, script).is_err() {
        println!("cargo:warning=cannot write .rc, skip exe icon");
        return;
    }

    let status = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .current_dir(&out)
        .status();
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg={}", res_file.display());
        }
        _ => println!("cargo:warning=rc.exe failed, skip exe icon"),
    }
}

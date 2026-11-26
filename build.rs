fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let resource = out.join("app.res");
    let status = std::process::Command::new("rc.exe")
        .args(["/nologo", "/c65001", "/I", "assets", "/fo"])
        .arg(&resource)
        .arg("assets/app.rc")
        .status()
        .expect("需要 Windows SDK rc.exe，请使用 scripts/build.ps1");
    assert!(status.success(), "资源编译失败");
    println!(
        "cargo:rustc-link-arg-bin=QuickSearch={}",
        resource.display()
    );
}

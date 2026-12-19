fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app.ico");
        res.set_manifest_file("assets/app.manifest");
        res.set("ProductName", "AirPodsGuard");
        res.set("FileDescription", "AirPods 麦克风自动防调音关闭与音频低延迟助手");
        res.set("LegalCopyright", "Open Source MIT License");
        if let Err(e) = res.compile() {
            println!("cargo:warning=winresource compile failed: {e}");
        }
    }
}

#[allow(unused_extern_crates)]
extern crate vergen;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "SpotiRust");
        res.set(
            "FileDescription",
            "SpotiRust — Ultra-Lightweight Native Spotify Desktop Client in Rust",
        );
        res.set("OriginalFilename", "SpotiRust.exe");
        res.set(
            "LegalCopyright",
            "Copyright (c) 2026 Kareem Alaa (MIT License)",
        );
        res.compile()
            .expect("failed to compile Windows icon/version resource");
    }
}

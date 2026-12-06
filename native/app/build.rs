fn main() {
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new()
            .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles)
            // Russian is the source text in @tr(); lang/{eng,ukr} hold the translations (see src/lang.rs).
            .with_bundled_translations("lang")
            .with_default_translation_context(slint_build::DefaultTranslationContext::None),
    )
    .unwrap();

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        const ICON_PATH: &str = "../packaging/assets/icon.ico";
        println!("cargo:rerun-if-changed={ICON_PATH}");
        println!("cargo:rerun-if-env-changed=BLOCKFIELD_DEV_BUILD");
        let dev = std::env::var("BLOCKFIELD_DEV_BUILD")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"));
        let product_name = if dev {
            "Blockfield Launcher DEV"
        } else {
            "Blockfield Launcher"
        };
        let mut res = tauri_winres::WindowsResource::new();
        res.set_icon(ICON_PATH)
            .set("ProductName", product_name)
            .set("FileDescription", product_name)
            .set("CompanyName", "Blockfield")
            .set("LegalCopyright", "Blockfield");
        res.compile_for(&["blockfield-native"]).unwrap();
    }
}

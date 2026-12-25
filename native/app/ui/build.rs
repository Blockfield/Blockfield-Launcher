const TRANSLATION_DOMAIN: &str = "blockfield-native";

fn main() {
    unsafe { std::env::set_var("CARGO_PKG_NAME", TRANSLATION_DOMAIN) };
    slint_build::compile_with_config(
        "app.slint",
        slint_build::CompilerConfiguration::new()
            .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles)
            .with_bundled_translations("../lang")
            .with_default_translation_context(slint_build::DefaultTranslationContext::None),
    )
    .unwrap();
}

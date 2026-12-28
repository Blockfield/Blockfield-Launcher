//! Phase-2 operation modules: Tauri-independent command bodies over
//! [`super::LauncherAppState`]. Each `src-tauri` wrapper keeps its exact
//! signature and error strings and forwards here.

pub mod archive;
pub mod install;
pub mod java;
pub mod launch;
pub mod pack_check;
pub mod settings;

#[cfg(test)]
pub(crate) fn test_state(
    app_data_dir: std::path::PathBuf,
    config: launcher_core::config::LauncherConfig,
) -> crate::LauncherAppState {
    use launcher_core::game::GameState;
    use launcher_net::download::{noop_guard_sink, Downloader};
    use std::sync::Arc;
    use tokio::sync::{Mutex, RwLock};

    let downloader = Arc::new(Downloader::new(
        Arc::new(|_| {}),
        Arc::new(|_, _| {}),
        noop_guard_sink(),
    ));
    crate::LauncherAppState {
        cancel_flag: downloader.cancel_flag.clone(),
        downloader,
        pack: RwLock::new(None),
        config: RwLock::new(config),
        app_data_dir,
        game: Arc::new(GameState::new(|_| {})),
        operation: Mutex::new(()),
        events: Arc::new(|_| {}),
    }
}

#[cfg(test)]
pub(crate) fn test_pack(
    profile: launcher_core::config::ClientProfile,
    server: &str,
) -> crate::PackState {
    use launcher_net::pack::{Artifact, LauncherInfo, PackMeta};

    let artifact = || Artifact {
        url: String::new(),
        sha256: String::new(),
        source: None,
    };
    crate::PackState {
        profile,
        info: LauncherInfo {
            pack: String::new(),
            server: server.into(),
            installer: artifact(),
            bootstrap: artifact(),
            java: Default::default(),
            skins: None,
            pack_mirrors: Vec::new(),
        },
        meta: PackMeta {
            version: "1.0".into(),
            index_hash: "hash".into(),
            minecraft: "1.21.1".into(),
            loader: None,
        },
    }
}

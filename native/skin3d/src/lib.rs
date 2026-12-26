//! Headless, caller-driven skinview3d 3.4.2 model port. See PORTING.md for provenance
//! and README.md for the visibility, time, drag and straight-alpha RGBA contract.

mod animation;
mod flat;
mod model;
mod renderer;
#[cfg(feature = "slint")]
pub mod slint;
#[cfg(feature = "slint")]
mod slint_pacing;
mod texture;

pub use animation::{OrbitControls, WalkingPose, auto_rotate_yaw, walking_pose};
pub use flat::flat_frame;
pub use renderer::{Frame, RenderSize, Renderer, gl_software_rasterizer, software_adapter_only};
pub use texture::{Cape, Model, Skin};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

fn invalid(message: &str) -> Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into()
}

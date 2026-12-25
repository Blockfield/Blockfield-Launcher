//! Compiled Slint UI of the launcher.
//!
//! Kept apart from `blockfield-native` so that editing Rust code does not
//! recompile the generated UI, which is over 11 MB of Rust.

slint::include_modules!();

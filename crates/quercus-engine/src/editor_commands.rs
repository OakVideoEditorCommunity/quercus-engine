//! Composite editor commands grouped by domain.
//!
//! These functions operate on the session's live `ProjectRef` and use quercus-undo
//! commands for user-visible edits. The dispatch layer supplies sequence/session
//! context; this layer owns graph validation and undo grouping.

pub mod prelude;
pub use prelude::*;
pub(crate) mod parameters;
mod project;
pub use parameters::*;
pub use project::*;
pub(crate) mod sequence;
pub use sequence::*;
mod sequence_properties;
pub use sequence_properties::*;
mod media;
pub use media::*;
mod library;
pub use library::*;
mod tracks;
pub use tracks::*;
mod transitions;
pub use transitions::*;
mod generators;
pub use generators::*;
mod editing;
pub use editing::*;
mod moving;
pub use moving::*;
mod multicam;
pub use multicam::*;
mod audio_bus;
pub use audio_bus::*;
mod submix_audio;
mod track_audio;
pub use submix_audio::*;
pub use track_audio::*;
mod audio_keyframes;
pub use audio_keyframes::*;
mod multicam_wizard;
pub use multicam_wizard::*;
mod edit_menu;
mod subtitles;
pub use edit_menu::*;
pub use subtitles::*;
#[cfg(test)]
mod tests;

//! Stateless projection of the committed canonical state. No shadow order book,
//! venue wire parsing, model training or invented latent events live here.
//!
//! All observation types live in `mm_core::contracts` (single source of truth);
//! this module re-exports them under the `observation_bridge` path so existing
//! callers keep working while the canonical implementation stays in mm-core.
pub use mm_core::contracts::{ModelRecovery, ModelRelease, ReleaseBuild, SupportDomain, delivered};
pub use mm_core::observation::{batch_signature, batch_with_content, content};

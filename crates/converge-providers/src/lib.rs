//! Model providers (DESIGN §8).
//!
//! The provider layer knows only `generate` and `health_check`; it never knows the
//! consensus algorithm (§2 responsibility boundaries).

pub mod endpoint;
mod mock;
mod openai;
mod provider;

pub use mock::MockProvider;
pub use openai::{HttpTimeouts, OpenAiCompatibleProvider};
pub use provider::{GenerationRequest, GenerationResponse, ModelProvider};

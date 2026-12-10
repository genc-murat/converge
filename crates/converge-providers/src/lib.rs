//! Model providers (DESIGN §8).
//!
//! The provider layer knows only `generate` and `health_check`; it never knows the
//! consensus algorithm (§2 responsibility boundaries).

mod anthropic;
pub mod endpoint;
mod gemini;
mod http;
mod mock;
mod openai;
mod provider;
mod router;

pub use anthropic::AnthropicProvider;
pub use gemini::GeminiProvider;
pub use http::HttpTimeouts;
pub use mock::MockProvider;
pub use openai::OpenAiCompatibleProvider;
pub use provider::{GenerationRequest, GenerationResponse, ModelProvider};
pub use router::PortfolioProvider;

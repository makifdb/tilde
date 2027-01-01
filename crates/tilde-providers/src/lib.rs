pub mod anthropic;
mod attachments;
pub mod auth;
pub mod catalog;
pub mod fireworks;
pub mod flyrouter;
mod gateway;
pub mod gemini;
pub mod mock;
pub mod openai;
pub mod opencode;
pub mod opengateway;
pub mod openrouter;
pub mod recorded;
pub mod responses;
pub mod retry;
pub mod sse;
mod stream_error;
mod transport;

pub use anthropic::AnthropicProvider;
pub use auth::{
    auth_spec, build_api_key_provider, catalog_auth, open_browser, provider_statuses_configured,
    provider_statuses_for_configured, unconfigured_provider, verify_api_key, AuthSource,
    CatalogAuth, ProviderAuthSpec, ProviderStatus, VerifyOutcome, PROVIDER_AUTH_SPECS,
};
pub use catalog::{
    parse_models_dev_provider, refresh_catalog, refresh_catalog_data, CatalogRefreshOutcome,
    CatalogRefreshReport,
};
pub use flyrouter::FlyRouterProvider;
pub use gemini::GeminiProvider;
pub use mock::{MockProvider, ScriptedProvider};
pub use openai::OpenAiProvider;
pub use opencode::OpenCodeProvider;
pub use opengateway::OpenGatewayProvider;
pub use openrouter::{catalog_models, parse_models, render_catalog, RemoteModel};
pub use recorded::{RecordedProvider, RecordingProvider};
pub use responses::OpenAiResponsesProvider;
pub use retry::{parse_retry_after, RetryOn, RetryPolicy};
pub use sse::SseDecoder;

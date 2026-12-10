//! Phantom: hooks for behaviour that lives above this crate. The root package
//! installs them at startup; an unset hook means there is nothing above.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use tokio::sync::RwLock;

use crate::acp::session_state::SessionState;
use crate::acp::types::PromptInputBlock;

/// Runs before a user prompt reaches the agent (the working tree checkpoint):
/// `(state, message_id, blocks)`.
pub type BeforePrompt = for<'a> fn(
    &'a Arc<RwLock<SessionState>>,
    Option<&'a str>,
    &'a [PromptInputBlock],
) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

static BEFORE_PROMPT: OnceLock<BeforePrompt> = OnceLock::new();

/// First installation wins.
pub fn install_before_prompt(hook: BeforePrompt) {
    let _ = BEFORE_PROMPT.set(hook);
}

pub(crate) async fn before_prompt(
    state: &Arc<RwLock<SessionState>>,
    message_id: Option<&str>,
    blocks: &[PromptInputBlock],
) {
    if let Some(hook) = BEFORE_PROMPT.get() {
        hook(state, message_id, blocks).await;
    }
}

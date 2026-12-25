//! Shared public OpenAI response values for supported protocol routes.

use std::time::Duration;

/// Public OpenAI API response bytes and headers.
#[derive(Debug)]
pub(crate) struct OpenAiResponse {
    pub(crate) status: u16,
    pub(crate) content_type: String,
    pub(crate) body: Vec<u8>,
    pub(crate) passthrough_headers: Vec<(String, String)>,
}

impl OpenAiResponse {
    /// Tells the client to wait `pause`, rounded up to whole seconds, before it tries again.
    pub(crate) fn retry_after(mut self, pause: Duration) -> Self {
        let seconds = pause.as_secs() + u64::from(pause.subsec_nanos() > 0);
        self.passthrough_headers
            .push(("retry-after".to_owned(), seconds.to_string()));
        self
    }
}

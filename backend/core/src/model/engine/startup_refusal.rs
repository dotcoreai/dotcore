//! Typed reasons an engine gives for refusing to start, read from its startup output.
//!
//! An engine's adapter recognizes its own refusal wording and reports it as one of these
//! reasons with the figures it printed, so the controller can explain the failure in operator
//! terms. Engines without a recognized refusal report none, and the failure stays generic.

/// An engine's own reason for stopping during startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StartupRefusal {
    /// The device had less free memory than the engine needs to start.
    InsufficientFreeMemory {
        needed_bytes: u64,
        free_bytes: u64,
        line: String,
    },

    /// The node's operating system is older than the engine runs on, so the engine can't start
    /// there at all.
    UnsupportedOperatingSystem {
        required: String,
        found: String,
        line: String,
    },

    /// The memory left for the KV cache can't hold one request at the context per request.
    InsufficientKvCacheMemory {
        context_tokens: u64,
        needed_bytes: u64,
        available_bytes: u64,
        line: String,
    },

    /// No memory was left for the KV cache once the model and its working memory were loaded.
    NoRoomForKvCache { line: String },
}

impl StartupRefusal {
    /// The output line the refusal was read from.
    pub(crate) fn line(&self) -> &str {
        match self {
            Self::InsufficientFreeMemory { line, .. }
            | Self::UnsupportedOperatingSystem { line, .. }
            | Self::InsufficientKvCacheMemory { line, .. }
            | Self::NoRoomForKvCache { line } => line,
        }
    }
}

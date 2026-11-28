/// Errors produced by the framework, channels and handlers.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A channel adapter failed (connection, send, protocol).
    #[error("channel `{channel}`: {message}")]
    Channel { channel: String, message: String },

    /// No adapter is registered for the channel a reply targets.
    #[error("unknown channel `{0}`")]
    UnknownChannel(String),

    /// Invalid or missing configuration.
    #[error("config: {0}")]
    Config(String),

    /// A handler failed.
    #[error("handler: {0}")]
    Handler(String),

    /// Any other error, e.g. from agent-specific code.
    #[error(transparent)]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// Convenience constructor for channel errors.
    pub fn channel(channel: impl Into<String>, message: impl std::fmt::Display) -> Self {
        Self::Channel {
            channel: channel.into(),
            message: message.to_string(),
        }
    }

    /// Convenience constructor for handler errors.
    pub fn handler(message: impl std::fmt::Display) -> Self {
        Self::Handler(message.to_string())
    }
}

/// Result alias using [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

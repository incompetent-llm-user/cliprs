use thiserror::Error;

/// Unified error type shared across all `cliprs` crates.
#[derive(Debug, Error)]
pub enum ClipError {
    #[error("capture error: {0}")]
    Capture(String),

    #[error("encoder error: {0}")]
    Encoder(String),

    #[error("audio error: {0}")]
    Audio(String),

    #[error("ring buffer error: {0}")]
    Buffer(String),

    #[error("muxer error: {0}")]
    Muxer(String),

    #[error("editor error: {0}")]
    Editor(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("hotkey error: {0}")]
    Hotkey(String),

    #[error("network error: {0}")]
    Network(String),

    #[error("unsupported on this platform: {0}")]
    PlatformUnsupported(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("channel closed: {0}")]
    ChannelClosed(String),

    #[error("storage cap reached: {usage_bytes} of {cap_bytes} bytes used by saved clips")]
    StorageCapReached {
        /// Combined size of clips currently in the output directory.
        usage_bytes: u64,
        /// Configured storage cap in bytes.
        cap_bytes: u64,
    },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to parse TOML configuration: {0}")]
    TomlDeserialize(#[from] toml::de::Error),

    #[error("failed to serialize TOML configuration: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[cfg(target_os = "windows")]
    #[error("Windows API error: {0}")]
    Windows(#[from] windows_core::Error),
}

/// Convenient crate-wide result alias.
pub type Result<T> = std::result::Result<T, ClipError>;

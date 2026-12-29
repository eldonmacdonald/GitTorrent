use std::io::{self, Read, Write};

/// The only way to reach another node.
pub trait Transport {
    type Stream: Read + Write;

    /// Connects to `peer` or fails. It must never fall back to a direct connection.
    fn connect(&self, peer: &str) -> io::Result<Self::Stream>;
}

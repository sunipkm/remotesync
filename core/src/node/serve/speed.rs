//! The other end of a speed test.

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::protocol::{Msg, write_msg};
use crate::transport::Stream;

/// Takes in `bytes`, and says so: the speed test's upload.
pub(super) async fn take_probe(stream: &mut Stream, bytes: u64) -> Result<()> {
    let mut sink = tokio::io::sink();
    let n = tokio::io::copy(&mut stream.take(bytes), &mut sink).await?;
    if n == bytes {
        write_msg(stream, &Msg::Accepted).await?;
    }
    Ok(())
}

/// Sends every 8 bytes back until the other device ends: the speed test's
/// round trips.
pub(super) async fn echo(stream: &mut Stream) -> Result<()> {
    write_msg(stream, &Msg::Accepted).await?;
    let mut ping = [0u8; 8];
    while stream.read_exact(&mut ping).await.is_ok() {
        stream.write_all(&ping).await?;
        stream.flush().await?;
    }
    Ok(())
}

/// Sends `bytes`: the speed test's download.
pub(super) async fn fill(stream: &mut Stream, bytes: u64) -> Result<()> {
    write_msg(stream, &Msg::Accepted).await?;
    let chunk = vec![0xA5u8; 256 << 10];
    let mut left = bytes;
    while left > 0 {
        let n = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        stream.write_all(chunk.get(..n).unwrap_or_default()).await?;
        left -= n as u64;
    }
    stream.flush().await?;
    Ok(())
}

//! Shared by the SYSTEM worker and the interactive host. Every write starts
//! with one complete wire frame and retries only the unwritten suffix.
use serde::{Deserialize, Serialize};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tailnet_desk_protocol::{encode_wire_message, ControlCommand, WireMessage, HOST_RESTARTING};
use tokio::io::{AsyncWrite, AsyncWriteExt};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostStop {
    #[default]
    Disconnect,
    Restart,
}

/// A cancelled writer can leave a partial video or clipboard packet on TLS.
/// Only append a disconnect at a packet boundary, even during a blocked write.
pub struct HostSessionWriter<W> {
    inner: W,
    partial: bool,
}

impl<W: AsyncWrite + Unpin> HostSessionWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            partial: false,
        }
    }

    pub async fn finish(&mut self, cause: HostStop) {
        if self.partial {
            return;
        }
        let reason = match cause {
            HostStop::Disconnect => "Host disconnected",
            HostStop::Restart => HOST_RESTARTING,
        };
        let message = WireMessage::SessionControl(ControlCommand::Disconnect {
            reason: reason.into(),
        });
        if let Ok(packet) = encode_wire_message(&message) {
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                self.inner.write_all(&packet).await?;
                self.inner.flush().await?;
                self.inner.shutdown().await
            })
            .await;
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for HostSessionWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, bytes);
        if let Poll::Ready(Ok(n)) = result {
            if n > 0 {
                self.partial = n != bytes.len();
            }
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_protocol::decode_wire_message;
    use tokio::io::{duplex, AsyncReadExt};

    #[tokio::test]
    async fn host_stop_sends_the_exact_legacy_disconnect_reason() {
        for (cause, expected) in [
            (HostStop::Disconnect, "Host disconnected"),
            (HostStop::Restart, "Host restarting"),
        ] {
            let (tx, mut rx) = duplex(512);
            HostSessionWriter::new(tx).finish(cause).await;
            let mut wire = Vec::new();
            rx.read_to_end(&mut wire).await.unwrap();
            assert_eq!(
                decode_wire_message(&wire).unwrap().0,
                WireMessage::SessionControl(ControlCommand::Disconnect {
                    reason: expected.into()
                })
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn never_splices_disconnect_into_a_partial_packet_or_waits_on_a_stuck_socket() {
        for partial in [true, false] {
            let (tx, mut rx) = duplex(3);
            let mut writer = HostSessionWriter::new(tx);
            assert_eq!(
                writer
                    .write(if partial { b"abcd" } else { b"abc" })
                    .await
                    .unwrap(),
                3
            );
            let start = tokio::time::Instant::now();
            let mut bytes = [0; 3];
            if partial {
                rx.read_exact(&mut bytes).await.unwrap();
            }
            writer.finish(HostStop::Disconnect).await;
            assert!(start.elapsed() <= Duration::from_millis(501));
            drop(writer);
            if !partial {
                rx.read_exact(&mut bytes).await.unwrap();
            }
            assert_eq!(&bytes, b"abc");
            assert_eq!(rx.read(&mut bytes).await.unwrap(), 0);
        }
    }
}

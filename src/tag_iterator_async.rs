use crate::connector::{AsyncIO, Connector, ConnectorError};
use crate::error_references::ErrorCode;
use crate::frame::command::{Command, PhaseStatus};
use crate::frame::{FRAME_HEADER, FrameError, RS485_ADDRESS, calculate_checksum};
use crate::tag::Tag;
use async_stream::stream;
use bytes::{Buf, BytesMut};
use futures_core::stream::Stream;
use std::io;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Instant, timeout_at};

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Connector<S> {
    // Keep partial frames on the connector: a deadline or a dropped iterator can
    // interrupt a read halfway through the header, payload or checksum.
    async fn inventory_frame(&mut self, deadline: Instant) -> Result<BytesMut, ConnectorError> {
        loop {
            let buf = &mut self.inventory_rx;
            let skip = buf
                .iter()
                .position(|&b| b == FRAME_HEADER)
                .unwrap_or(buf.len());
            buf.advance(skip);
            if buf.len() >= 2 {
                let size = usize::from(buf[1]) + 2;
                if size < 5 {
                    buf.advance(1);
                    continue;
                }
                if buf.len() >= size {
                    if calculate_checksum(&buf[..size - 1]) != buf[size - 1] {
                        buf.advance(1);
                        return Err(FrameError::InvalidChecksum.into());
                    }
                    return Ok(buf.split_to(size));
                }
            }

            let mut chunk = [0; 512];
            if Instant::now() >= deadline {
                return Err(ConnectorError::Timeout);
            }
            let n = timeout_at(deadline, self.read(&mut chunk))
                .await
                .map_err(|_| ConnectorError::Timeout)??;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            self.inventory_rx.extend_from_slice(&chunk[..n]);
        }
    }

    pub(crate) async fn finish_pending_inventory(&mut self) -> Result<(), ConnectorError> {
        if let Some(opcode) = self.pending_inventory {
            let deadline = Instant::now() + self.timeout_waiting_packet;
            loop {
                match self.inventory_frame(deadline).await {
                    Ok(frame) if is_terminal(&frame, opcode) => break,
                    Ok(_) | Err(ConnectorError::Frame(_)) => {}
                    Err(ConnectorError::Timeout) => return Err(lost_boundary()),
                    Err(err) => return Err(err),
                }
            }
            self.pending_inventory = None;
            self.inventory_rx.clear();
        }
        Ok(())
    }
}

fn is_terminal(frame: &[u8], opcode: u8) -> bool {
    frame[2] == RS485_ADDRESS && frame[3] == opcode && matches!(frame[1], 4 | 10)
}

fn decode_item(cmd: &Command, phase: &PhaseStatus, frame: &[u8]) -> Result<Tag, FrameError> {
    let data = &frame[4..frame.len() - 1];
    if let Command::FastSwitchAntInventory(antennas, ..) = cmd {
        if let [antenna, code] = data {
            let code = ErrorCode::try_from_hex(*code)
                .ok_or_else(|| FrameError::InvalidPacket(frame.to_vec()))?;
            return Err(FrameError::FastSwitchingAntConfiguration(
                code,
                *antenna,
                antennas.clone(),
            ));
        }
    }
    let has_phase = matches!(phase, PhaseStatus::On);
    let overhead = if has_phase { 6 } else { 4 };
    if data.len() < overhead
        || data[0] >> 2 > 0x3b
        || data.len() - overhead != usize::from(data[1] >> 3) * 2
    {
        return Err(FrameError::TagParsingError(frame.to_vec()));
    }
    (if has_phase {
        Tag::from_raw_with_phase(data)
    } else {
        Tag::from_raw(data)
    })
    .map_err(|_| FrameError::TagParsingError(frame.to_vec()))
}

fn lost_boundary() -> ConnectorError {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "inventory end missing; reconnect reader",
    )
    .into()
}

/// Streams tags in wire order. A round deadline yields one timeout. Continue polling
/// to receive late tags until the terminal frame, or an I/O error requiring reconnect.
pub fn tag_stream_async<S>(
    connector: &mut Connector<S>,
    sent_command: Command,
) -> impl Stream<Item = Result<Tag, ConnectorError>> + '_
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    stream! {
        let (opcode, phase) = match &sent_command {
            Command::FastSwitchAntInventory(_, _, _, _, phase, _) => (0x8a, phase),
            Command::CustomizeSessionTargetInventory(_, _, phase, _) => (0x8b, phase),
            _ => { yield Err(FrameError::InvalidSentCommand(sent_command.clone()).into()); return; }
        };
        if let Err(e) = connector.finish_pending_inventory().await {
            yield Err(e);
            return;
        }
        let frame = match crate::frame::Frame::new(&sent_command) {
            Ok(frame) => frame.to_bytes(),
            Err(err) => { yield Err(err.into()); return; }
        };
        // Cancellation can occur after transmission but before flush completes.
        connector.pending_inventory = Some(opcode);
        if let Err(e) = connector.send_frame(&frame).await {
            yield Err(e.into());
            return;
        }
        let mut deadline = Instant::now() + connector.timeout_waiting_packet;
        let mut recovering = false;
        loop {
            let frame = match connector.inventory_frame(deadline).await {
                Ok(frame) => frame,
                Err(ConnectorError::Timeout) if !recovering => {
                    recovering = true;
                    deadline = Instant::now() + connector.timeout_waiting_packet;
                    yield Err(ConnectorError::Timeout);
                    continue;
                }
                Err(ConnectorError::Timeout) => { yield Err(lost_boundary()); return; }
                Err(err @ ConnectorError::Frame(_)) => { yield Err(err); continue; }
                Err(err) => { yield Err(err); return; }
            };
            if frame[2] != RS485_ADDRESS || frame[3] != opcode {
                yield Err(FrameError::InvalidPacketOrder(sent_command.clone(), frame.to_vec()).into());
                continue;
            }
            if is_terminal(&frame, opcode) {
                connector.pending_inventory = None;
                connector.inventory_rx.clear();
                if frame[1] == 4 {
                    let err = match ErrorCode::try_from_hex(frame[4]) {
                        Some(code) => FrameError::FailedResponse(code, vec![frame[4]]),
                        None => FrameError::InvalidPacket(frame.to_vec()),
                    };
                    yield Err(err.into());
                }
                return;
            }
            yield decode_item(&sent_command, phase, &frame).map_err(ConnectorError::from);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frequency_references::Spectrum;
    use futures_util::{FutureExt, StreamExt};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    fn setup() -> (Connector<DuplexStream>, DuplexStream) {
        let (port, device) = duplex(1024);
        (
            Connector::new(
                port,
                8,
                vec![25],
                (Spectrum::ETSI, 865.0, 868.0),
                Some(Duration::from_millis(750)),
            ),
            device,
        )
    }

    fn frame(payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xa0, payload.len() as u8 + 3, 1, 0x8a];
        bytes.extend_from_slice(payload);
        bytes.push(calculate_checksum(&bytes));
        bytes
    }

    fn tag(id: u8) -> Vec<u8> {
        frame(&[0, 0x08, 0, 0, id, 50])
    }
    fn footer(count: u8) -> Vec<u8> {
        frame(&[0, 0, count, 0, 0, 0, 100])
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_inventory_command_does_not_send_or_leave_pending_inventory() {
        let (mut reader, mut device) = setup();
        let mut stream = Box::pin(reader.new_fast_switching_antenna_iterator(vec![(0, 1); 9]));
        assert!(matches!(
            stream.next().await,
            Some(Err(ConnectorError::Frame(FrameError::TooManyAntennas {
                actual: 9,
                max: 8,
            })))
        ));
        assert!(stream.next().await.is_none());
        drop(stream);
        assert!(reader.pending_inventory.is_none());
        assert!(device.read_u8().now_or_never().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn yields_tags_before_and_after_a_timeout_and_waits_for_the_footer() {
        let (mut reader, mut device) = setup();
        let mut stream = Box::pin(reader.new_fast_switching_antenna_iterator(vec![(0, 1)]));
        device.write_all(&tag(1)).await.unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap().epc, "0001");
        let later = tag(2);
        device.write_all(&later[..3]).await.unwrap();
        assert!(matches!(
            stream.next().await,
            Some(Err(ConnectorError::Timeout))
        ));
        let mut tail = later[3..].to_vec();
        tail.extend(footer(2));
        device.write_all(&tail).await.unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap().epc, "0002");
        assert!(stream.next().await.is_none());
        drop(stream);
        let mut next = Box::pin(reader.new_fast_switching_antenna_iterator(vec![(0, 1)]));
        device.write_all(&footer(0)).await.unwrap();
        assert!(next.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_stream_drains_partial_footer_before_next_command() {
        let (mut reader, mut device) = setup();
        let end = footer(0);
        let mut stream = Box::pin(reader.new_fast_switching_antenna_iterator(vec![(0, 1)]));
        device.write_all(&end[..5]).await.unwrap();
        assert!(matches!(
            stream.next().await,
            Some(Err(ConnectorError::Timeout))
        ));
        let mut command = [0; 34];
        device.read_exact(&mut command).await.unwrap();
        drop(stream);
        let mut next = Box::pin(reader.new_fast_switching_antenna_iterator(vec![(0, 1)]));
        assert!(next.next().now_or_never().is_none());
        assert!(device.read_u8().now_or_never().is_none());
        device.write_all(&end[5..]).await.unwrap();
        assert!(next.next().now_or_never().is_none());
        device.read_exact(&mut command).await.unwrap();
        device.write_all(&tag(3)).await.unwrap();
        assert_eq!(next.next().await.unwrap().unwrap().epc, "0003");
    }

    #[tokio::test(start_paused = true)]
    async fn missing_terminal_frame_requires_reconnection_without_resending() {
        let (mut reader, mut device) = setup();
        let mut stream = Box::pin(reader.new_fast_switching_antenna_iterator(vec![(0, 1)]));
        assert!(matches!(
            stream.next().await,
            Some(Err(ConnectorError::Timeout))
        ));
        assert!(
            matches!(stream.next().await, Some(Err(ConnectorError::Io(e))) if e.kind()==io::ErrorKind::TimedOut)
        );
        drop(stream);
        let mut command = [0; 34];
        device.read_exact(&mut command).await.unwrap();
        assert!(matches!(
            reader.send_command(&Command::GetFirmwareVersion).await,
            Err(ConnectorError::Io(_))
        ));
        assert!(device.read_u8().now_or_never().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_frames_and_antenna_errors_do_not_hide_following_tags() {
        let (mut reader, mut device) = setup();
        let mut stream = Box::pin(reader.new_fast_switching_antenna_iterator(vec![(0, 1)]));
        let mut bytes = tag(7);
        *bytes.last_mut().unwrap() ^= 1;
        bytes.extend(frame(&[0, 0x22]));
        bytes.extend(tag(8));
        bytes.extend(footer(1));
        device.write_all(&bytes).await.unwrap();
        assert!(matches!(
            stream.next().await,
            Some(Err(ConnectorError::Frame(FrameError::InvalidChecksum)))
        ));
        assert!(matches!(
            stream.next().await,
            Some(Err(ConnectorError::Frame(
                FrameError::FastSwitchingAntConfiguration(..)
            )))
        ));
        assert_eq!(stream.next().await.unwrap().unwrap().epc, "0008");
        assert!(stream.next().await.is_none());
    }
}

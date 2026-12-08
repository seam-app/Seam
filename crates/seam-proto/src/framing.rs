use std::io::{self, Read, Write};

use thiserror::Error;

use crate::Message;

/// Maximum permitted payload size of a single framed message (64 KiB).
pub const MAX_FRAME_SIZE: usize = 64 * 1024;

/// Size in bytes of the little-endian `u32` length prefix.
pub const LENGTH_PREFIX_SIZE: usize = 4;

/// Errors produced while encoding, decoding, reading, or writing framed messages.
#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("frame payload size {len} exceeds maximum allowed {max} bytes")]
    FrameTooLarge { len: usize, max: usize },

    #[error("frame contains {count} unexpected trailing bytes")]
    TrailingBytes { count: usize },

    #[error("postcard serialization/deserialization failed: {0}")]
    Postcard(#[from] postcard::Error),

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Serialize a [`Message`] into raw `postcard` bytes (without the 4-byte length prefix),
/// enforcing [`MAX_FRAME_SIZE`].
pub fn encode_message(msg: &Message) -> Result<Vec<u8>, ProtoError> {
    let payload = postcard::to_allocvec(msg)?;
    if payload.len() > MAX_FRAME_SIZE {
        return Err(ProtoError::FrameTooLarge {
            len: payload.len(),
            max: MAX_FRAME_SIZE,
        });
    }
    Ok(payload)
}

/// Deserialize a [`Message`] from raw `postcard` bytes (without the 4-byte length prefix),
/// enforcing [`MAX_FRAME_SIZE`] and rejecting trailing unconsumed bytes.
pub fn decode_message(bytes: &[u8]) -> Result<Message, ProtoError> {
    if bytes.len() > MAX_FRAME_SIZE {
        return Err(ProtoError::FrameTooLarge {
            len: bytes.len(),
            max: MAX_FRAME_SIZE,
        });
    }
    let (msg, rest) = postcard::take_from_bytes::<Message>(bytes)?;
    if !rest.is_empty() {
        return Err(ProtoError::TrailingBytes { count: rest.len() });
    }
    Ok(msg)
}

/// Encode a [`Message`] into a freshly allocated length-prefixed frame
/// (`u32` little-endian length + `postcard` payload).
pub fn encode_frame(msg: &Message) -> Result<Vec<u8>, ProtoError> {
    let mut buf = Vec::new();
    encode_frame_into(msg, &mut buf)?;
    Ok(buf)
}

/// Append a length-prefixed frame for `msg` into `buf`.
///
/// On error `buf` is restored to its original length.
pub fn encode_frame_into(msg: &Message, buf: &mut Vec<u8>) -> Result<(), ProtoError> {
    let start = buf.len();
    let payload = encode_message(msg)?;
    let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::FrameTooLarge {
        len: payload.len(),
        max: MAX_FRAME_SIZE,
    })?;
    buf.reserve(LENGTH_PREFIX_SIZE + payload.len());
    buf.extend_from_slice(&len_u32.to_le_bytes());
    buf.extend_from_slice(&payload);
    debug_assert_eq!(buf.len() - start, LENGTH_PREFIX_SIZE + payload.len());
    Ok(())
}

/// Attempt to decode one complete length-prefixed frame from the start of `buf`.
///
/// Returns:
/// - `Ok(Some((msg, bytes_consumed)))` if a full frame is present.
/// - `Ok(None)` if more bytes are needed.
/// - `Err(ProtoError::FrameTooLarge { .. })` if the length prefix exceeds [`MAX_FRAME_SIZE`].
/// - `Err(ProtoError::Postcard(..))` if the payload is malformed.
pub fn decode_frame(buf: &[u8]) -> Result<Option<(Message, usize)>, ProtoError> {
    if buf.len() < LENGTH_PREFIX_SIZE {
        return Ok(None);
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME_SIZE {
        return Err(ProtoError::FrameTooLarge {
            len,
            max: MAX_FRAME_SIZE,
        });
    }
    let total = LENGTH_PREFIX_SIZE + len;
    if buf.len() < total {
        return Ok(None);
    }
    let msg = postcard::from_bytes(&buf[LENGTH_PREFIX_SIZE..total])?;
    Ok(Some((msg, total)))
}

/// Synchronously read one length-prefixed [`Message`] frame from `reader`.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Message, ProtoError> {
    let mut header = [0u8; LENGTH_PREFIX_SIZE];
    reader.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME_SIZE {
        return Err(ProtoError::FrameTooLarge {
            len,
            max: MAX_FRAME_SIZE,
        });
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    decode_message(&payload)
}

/// Synchronously write one length-prefixed [`Message`] frame to `writer` and flush.
pub fn write_frame<W: Write>(writer: &mut W, msg: &Message) -> Result<(), ProtoError> {
    let frame = encode_frame(msg)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

#[cfg(feature = "tokio")]
mod async_codec {
    use bytes::{Buf, BufMut, BytesMut};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio_util::codec::{Decoder, Encoder};

    use super::{decode_message, encode_message, ProtoError, LENGTH_PREFIX_SIZE, MAX_FRAME_SIZE};
    use crate::Message;

    /// Asynchronously read one raw length-prefixed payload (up to `max_len`, capped at
    /// [`MAX_FRAME_SIZE`]) from `reader`.
    pub async fn read_raw_frame_async<R: AsyncRead + Unpin>(
        reader: &mut R,
    ) -> Result<Vec<u8>, ProtoError> {
        let mut header = [0u8; LENGTH_PREFIX_SIZE];
        reader.read_exact(&mut header).await?;
        let len = u32::from_le_bytes(header) as usize;
        if len > MAX_FRAME_SIZE {
            return Err(ProtoError::FrameTooLarge {
                len,
                max: MAX_FRAME_SIZE,
            });
        }
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).await?;
        Ok(payload)
    }

    /// Asynchronously write one raw length-prefixed payload (up to [`MAX_FRAME_SIZE`]) to
    /// `writer` and flush immediately.
    pub async fn write_raw_frame_async<W: AsyncWrite + Unpin>(
        writer: &mut W,
        payload: &[u8],
    ) -> Result<(), ProtoError> {
        if payload.len() > MAX_FRAME_SIZE {
            return Err(ProtoError::FrameTooLarge {
                len: payload.len(),
                max: MAX_FRAME_SIZE,
            });
        }
        let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::FrameTooLarge {
            len: payload.len(),
            max: MAX_FRAME_SIZE,
        })?;
        let mut frame = Vec::with_capacity(LENGTH_PREFIX_SIZE + payload.len());
        frame.extend_from_slice(&len_u32.to_le_bytes());
        frame.extend_from_slice(payload);
        writer.write_all(&frame).await?;
        writer.flush().await?;
        Ok(())
    }

    /// Asynchronously read one length-prefixed [`Message`] from `reader`.
    pub async fn read_frame_async<R: AsyncRead + Unpin>(
        reader: &mut R,
    ) -> Result<Message, ProtoError> {
        let payload = read_raw_frame_async(reader).await?;
        decode_message(&payload)
    }

    /// Asynchronously write one length-prefixed [`Message`] to `writer` and flush immediately.
    pub async fn write_frame_async<W: AsyncWrite + Unpin>(
        writer: &mut W,
        msg: &Message,
    ) -> Result<(), ProtoError> {
        let payload = encode_message(msg)?;
        write_raw_frame_async(writer, &payload).await
    }

    /// `tokio_util::codec` [`Decoder`] / [`Encoder`] for length-prefixed postcard [`Message`]s.
    #[derive(Debug, Clone, Copy)]
    pub struct FrameCodec {
        max_frame_size: usize,
    }

    impl Default for FrameCodec {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FrameCodec {
        /// Create a codec enforcing [`MAX_FRAME_SIZE`].
        pub fn new() -> Self {
            Self {
                max_frame_size: MAX_FRAME_SIZE,
            }
        }

        /// Create a codec with a custom maximum frame size (clamped to [`MAX_FRAME_SIZE`]).
        pub fn with_max_frame_size(max_frame_size: usize) -> Self {
            Self {
                max_frame_size: max_frame_size.min(MAX_FRAME_SIZE),
            }
        }
    }

    impl Decoder for FrameCodec {
        type Item = Message;
        type Error = ProtoError;

        fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
            if src.len() < LENGTH_PREFIX_SIZE {
                return Ok(None);
            }
            let len = u32::from_le_bytes([src[0], src[1], src[2], src[3]]) as usize;
            if len > self.max_frame_size {
                return Err(ProtoError::FrameTooLarge {
                    len,
                    max: self.max_frame_size,
                });
            }
            let total = LENGTH_PREFIX_SIZE + len;
            if src.len() < total {
                src.reserve(total - src.len());
                return Ok(None);
            }
            src.advance(LENGTH_PREFIX_SIZE);
            let payload = src.split_to(len);
            let msg = decode_message(&payload)?;
            Ok(Some(msg))
        }
    }

    impl Encoder<&Message> for FrameCodec {
        type Error = ProtoError;

        fn encode(&mut self, item: &Message, dst: &mut BytesMut) -> Result<(), Self::Error> {
            let payload = encode_message(item)?;
            if payload.len() > self.max_frame_size {
                return Err(ProtoError::FrameTooLarge {
                    len: payload.len(),
                    max: self.max_frame_size,
                });
            }
            let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::FrameTooLarge {
                len: payload.len(),
                max: self.max_frame_size,
            })?;
            dst.reserve(LENGTH_PREFIX_SIZE + payload.len());
            dst.put_u32_le(len_u32);
            dst.put_slice(&payload);
            Ok(())
        }
    }

    impl Encoder<Message> for FrameCodec {
        type Error = ProtoError;

        fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), Self::Error> {
            Encoder::<&Message>::encode(self, &item, dst)
        }
    }
}

#[cfg(feature = "tokio")]
pub use async_codec::{
    read_frame_async, read_raw_frame_async, write_frame_async, write_raw_frame_async, FrameCodec,
};

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use uuid::Uuid;

    use super::*;
    use crate::{
        Button, DisplayInfo, HostInfo, JoinReply, Layout, MemberRejectReason, ModifierLayout,
        MomentumPhase, Motion, Os, Placement, PointerDevice, ScrollEvent, ScrollPhase, SpaceMember,
        SpaceOptions, SpaceState, PROTOCOL_VERSION,
    };

    fn sample_messages() -> Vec<Message> {
        let h1 = Uuid::from_u128(1);
        let h2 = Uuid::from_u128(2);
        let disp = DisplayInfo {
            id: 42,
            name: "DELL U2720Q".to_string(),
            local_x: -1920,
            local_y: 0,
            width: 1920,
            height: 1080,
            scale: 2.0,
            primary: true,
        };
        let sample_state = SpaceState {
            space_id: Uuid::from_u128(999),
            name: "Studio".to_string(),
            owner_id: h1,
            owner_signing_pub: [0x11; 32],
            allow_joins: true,
            has_password: true,
            members: vec![SpaceMember {
                host_id: h1,
                name: "Workstation".to_string(),
                os: Os::Windows,
                static_pub: [0x22; 32],
                added_at: 1_700_000_000,
            }],
            version: 1,
            signature: vec![0x33; 64],
        };
        vec![
            Message::Hello {
                version: PROTOCOL_VERSION,
                host: HostInfo {
                    id: h1,
                    name: "Workstation".to_string(),
                    os: Os::Windows,
                    displays: vec![disp.clone()],
                },
                udp_port: 24800,
                udp_nonce: [0xAB; 32],
                space_state: Some(sample_state.clone()),
            },
            Message::Displays {
                displays: vec![disp],
            },
            Message::Layout(Layout::new(
                7,
                h1,
                vec![
                    Placement {
                        host: h1,
                        display_id: 1,
                        gx: 0,
                        gy: 0,
                        w: 1920,
                        h: 1080,
                    },
                    Placement {
                        host: h2,
                        display_id: 2,
                        gx: 1920,
                        gy: -100,
                        w: 2560,
                        h: 1440,
                    },
                ],
            )),
            Message::SpaceOptions(SpaceOptions::new(3, h1, false, ModifierLayout::CtrlCmdSwap)),
            Message::Focus {
                driver: h1,
                host: h2,
                epoch: 12,
            },
            Message::FocusGrant {
                driver: h1,
                epoch: 13,
                to: h2,
                display_id: 2,
                x: 0.0,
                y: 540.5,
            },
            Message::FocusTake {
                epoch: 13,
                requester: h1,
                display_id: 1,
                x: 1919.0,
                y: 500.0,
            },
            Message::ReleaseAll,
            Message::Motion(Motion {
                epoch: 13,
                seq: 42,
                cum_dx: -12.5,
                cum_dy: 3.25,
            }),
            Message::MouseButton {
                epoch: 13,
                motion_seq: 42,
                cum_dx: -12.5,
                cum_dy: 3.25,
                button: Button::Back,
                down: true,
                hops: 0,
            },
            Message::Scroll {
                epoch: 13,
                motion_seq: 42,
                cum_dx: -12.5,
                cum_dy: 3.25,
                ev: ScrollEvent {
                    dx: 0.0,
                    dy: -120.0,
                    precise: false,
                    device: PointerDevice::Mouse,
                    phase: ScrollPhase::None,
                    momentum: MomentumPhase::None,
                },
                hops: 0,
            },
            Message::Key {
                epoch: 13,
                motion_seq: 42,
                cum_dx: -12.5,
                cum_dy: 3.25,
                usage: 0x04,
                down: true,
                hops: 0,
            },
            Message::KeyRepeat {
                epoch: 13,
                motion_seq: 42,
                cum_dx: -12.5,
                cum_dy: 3.25,
                usage: 0x04,
                hops: 1,
            },
            Message::Ping {
                t: 123_456_789,
                udp_rx_seen: true,
            },
            Message::Pong {
                t: 123_456_789,
                udp_rx_seen: false,
            },
            Message::Clipboard {
                text: "Hello, Seam! 🚀".to_string(),
            },
            Message::ClipboardBulkEndpoint {
                port: 24801,
                token: [0x5A; 32],
            },
            Message::ClipboardOffer(crate::ClipboardMeta {
                seq: 9,
                origin: h1,
                kind: crate::ClipboardKind::Files,
                summary_name: "archive.zip".to_string(),
                total_bytes: 1_048_576,
                file_count: 1,
            }),
            Message::SpaceState(sample_state.clone()),
            Message::JoinRequest {
                version: PROTOCOL_VERSION,
                host: HostInfo {
                    id: h2,
                    name: "MacBook".to_string(),
                    os: Os::MacOs,
                    displays: Vec::new(),
                },
            },
            Message::JoinReply(JoinReply::Accepted {
                space_state: sample_state.clone(),
                member_psk: [0x55; 32],
            }),
            Message::JoinReply(JoinReply::NotOwner),
            Message::JoinReply(JoinReply::JoinsClosed),
            Message::MemberRejected {
                reason: MemberRejectReason::Removed,
                space_state: Some(sample_state),
            },
            Message::LayoutApplyError {
                layout_version: 9,
                host: h1,
                message: "OS rejected arrangement".into(),
            },
            Message::ClipboardCancel { origin: h1, transfer_id: 42, ack: false },
        ]
    }

    #[test]
    fn protocol_six_preserves_topology_cancel_and_file_offer_indices() {
        let host = Uuid::nil();
        let topology = Message::TopologyLayout {
            profile: crate::LayoutProfile {
                topology: Vec::new(),
                layout: crate::Layout::new(1, host, Vec::new()),
                last_used: 1,
            },
            update: crate::TopologyUpdate::Saved,
        };
        let cancel = Message::ClipboardCancel { origin: host, transfer_id: 1, ack: false };
        assert_eq!(postcard::to_allocvec(&topology).unwrap()[0], 23);
        assert_eq!(postcard::to_allocvec(&cancel).unwrap()[0], 24);
        let offer = Message::ClipboardFileOffer {
            meta: crate::ClipboardMeta {
                seq: 1,
                origin: host,
                kind: crate::ClipboardKind::Files,
                summary_name: "f".into(),
                total_bytes: 0,
                file_count: 1,
            },
            transfer_id: 1,
            content_id: [0; 32],
            offset: 0,
            last: true,
            entries: vec![],
        };
        let request = Message::ClipboardFileRequest {
            seq: 1,
            transfer_id: 1,
        };
        assert_eq!(postcard::to_allocvec(&offer).unwrap()[0], 25);
        assert_eq!(postcard::to_allocvec(&request).unwrap()[0], 26);
        let unavailable = Message::ClipboardFileUnavailable {
            origin: host,
            transfer_id: 1,
        };
        assert_eq!(postcard::to_allocvec(&unavailable).unwrap()[0], 27);
        let status = Message::Availability { serial: 3, status: crate::InputAvailability::Asleep, fence: Some(7) };
        assert_eq!(postcard::to_allocvec(&status).unwrap()[0], 28);
        for msg in [offer, request, unavailable, status] {
            assert_eq!(decode_message(&encode_message(&msg).unwrap()).unwrap(), msg);
        }
    }

    #[test]
    fn sync_round_trip_all_message_variants() {
        for msg in sample_messages() {
            let encoded = encode_frame(&msg).expect("encode_frame");
            let (decoded, consumed) = decode_frame(&encoded)
                .expect("decode_frame")
                .expect("complete frame");
            assert_eq!(consumed, encoded.len());
            assert_eq!(decoded, msg);

            let mut stream = Vec::new();
            write_frame(&mut stream, &msg).expect("write_frame");
            let mut cursor = Cursor::new(stream);
            let read_back = read_frame(&mut cursor).expect("read_frame");
            assert_eq!(read_back, msg);
        }
    }

    #[test]
    fn partial_frame_returns_none_until_complete() {
        let msg = Message::Motion(Motion {
            epoch: 1,
            seq: 7,
            cum_dx: 5.0,
            cum_dy: -2.0,
        });
        let frame = encode_frame(&msg).unwrap();
        for split in 0..frame.len() {
            assert!(decode_frame(&frame[..split]).unwrap().is_none());
        }
        let (decoded, used) = decode_frame(&frame).unwrap().unwrap();
        assert_eq!(decoded, msg);
        assert_eq!(used, frame.len());
    }

    #[test]
    fn rejects_oversized_frame_on_encode_and_decode() {
        let huge = Message::Clipboard {
            text: "x".repeat(MAX_FRAME_SIZE + 1),
        };
        assert!(matches!(
            encode_frame(&huge),
            Err(ProtoError::FrameTooLarge { .. })
        ));

        let mut bad_header = Vec::new();
        bad_header.extend_from_slice(&((MAX_FRAME_SIZE as u32) + 1).to_le_bytes());
        assert!(matches!(
            decode_frame(&bad_header),
            Err(ProtoError::FrameTooLarge { .. })
        ));

        let mut cursor = Cursor::new(bad_header);
        assert!(matches!(
            read_frame(&mut cursor),
            Err(ProtoError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn multiple_concatenated_frames() {
        let msgs = sample_messages();
        let mut buf = Vec::new();
        for m in &msgs {
            encode_frame_into(m, &mut buf).unwrap();
        }
        let mut offset = 0;
        let mut decoded = Vec::new();
        while let Some((m, used)) = decode_frame(&buf[offset..]).unwrap() {
            offset += used;
            decoded.push(m);
        }
        assert_eq!(offset, buf.len());
        assert_eq!(decoded, msgs);
    }

    #[test]
    fn json_layout_missing_updated_by_defaults_to_nil_uuid() {
        let json = r#"{"version":3,"placements":[]}"#;
        let layout: Layout = serde_json::from_str(json).unwrap();
        assert_eq!(layout.version, 3);
        assert_eq!(layout.updated_by, Uuid::nil());
        assert!(layout.placements.is_empty());
    }

    #[test]
    fn json_serializes_camel_case_and_accepts_snake_case_aliases() {
        let host = Uuid::from_u128(42);
        let disp = DisplayInfo {
            id: 7,
            name: "BenQ BL2700".to_string(),
            local_x: -1920,
            local_y: 120,
            width: 1920,
            height: 1080,
            scale: 1.5,
            primary: false,
        };
        let disp_json = serde_json::to_string(&disp).unwrap();
        assert!(disp_json.contains("\"localX\":-1920"));
        assert!(disp_json.contains("\"localY\":120"));
        assert!(!disp_json.contains("local_x"));

        let legacy_disp: DisplayInfo = serde_json::from_str(
            r#"{"id":7,"name":"BenQ BL2700","local_x":-1920,"local_y":120,"width":1920,"height":1080,"scale":1.5,"primary":false}"#,
        )
        .unwrap();
        assert_eq!(legacy_disp, disp);
        assert_eq!(serde_json::from_str::<DisplayInfo>(&disp_json).unwrap(), disp);

        let layout = Layout::new(
            4,
            host,
            vec![Placement {
                host,
                display_id: 7,
                gx: 0,
                gy: 0,
                w: 1920,
                h: 1080,
            }],
        );
        let layout_json = serde_json::to_string(&layout).unwrap();
        assert!(layout_json.contains("\"updatedBy\""));
        assert!(layout_json.contains("\"displayId\":7"));
        assert!(!layout_json.contains("updated_by"));
        assert!(!layout_json.contains("display_id"));

        let legacy_layout_json = format!(
            r#"{{"version":4,"updated_by":"{host}","placements":[{{"host":"{host}","display_id":7,"gx":0,"gy":0,"w":1920,"h":1080}}]}}"#
        );
        assert_eq!(
            serde_json::from_str::<Layout>(&legacy_layout_json).unwrap(),
            layout
        );
        assert_eq!(
            serde_json::from_str::<Layout>(&layout_json).unwrap(),
            layout
        );

        assert_eq!(PROTOCOL_VERSION, 8);
        let block: Layout = serde_json::from_str(&legacy_layout_json.replace("\"display_id\":7,", "")).unwrap();
        assert_eq!(block.placements[0].display_id, 0);
        assert!(block.is_host_locked(host));
        let opts = SpaceOptions::new(5, host, false, ModifierLayout::CtrlCmdSwap);
        let opts_json = serde_json::to_string(&opts).unwrap();
        assert!(opts_json.contains("\"updatedBy\""));
        assert!(opts_json.contains("\"combineDevices\":false"));
        assert!(opts_json.contains("\"modifierLayout\":\"ctrlCmdSwap\""));
        let snake_opts: SpaceOptions = serde_json::from_str(&format!(
            r#"{{"version":5,"updated_by":"{host}","combine_devices":false,"modifier_layout":"ctrlCmdSwap"}}"#
        ))
        .unwrap();
        assert_eq!(snake_opts, opts);

        // Verify ModifierLayout JSON wire strings match spec exactly.
        assert_eq!(
            serde_json::to_string(&ModifierLayout::Positional).unwrap(),
            "\"positional\""
        );
        assert_eq!(
            serde_json::to_string(&ModifierLayout::CtrlCmdSwap).unwrap(),
            "\"ctrlCmdSwap\""
        );
        assert_eq!(
            serde_json::to_string(&ModifierLayout::None).unwrap(),
            "\"none\""
        );
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn async_helpers_and_codec_round_trip() {
        use bytes::BytesMut;
        use tokio_util::codec::{Decoder, Encoder};

        let msgs = sample_messages();

        // 1. Test tokio duplex async read/write helpers.
        let (mut client, mut server) = tokio::io::duplex(4096);
        let to_send = msgs.clone();
        let writer = tokio::spawn(async move {
            for m in &to_send {
                write_frame_async(&mut client, m).await.unwrap();
            }
        });
        for expected in &msgs {
            let got = read_frame_async(&mut server).await.unwrap();
            assert_eq!(&got, expected);
        }
        writer.await.unwrap();

        // 2. Test FrameCodec Encoder/Decoder with arbitrary chunking.
        let mut codec = FrameCodec::new();
        let mut wire = BytesMut::new();
        for m in &msgs {
            codec.encode(m, &mut wire).unwrap();
        }

        let mut feed = BytesMut::new();
        let mut decoded = Vec::new();
        for byte in wire.as_ref() {
            feed.extend_from_slice(&[*byte]);
            while let Some(m) = codec.decode(&mut feed).unwrap() {
                decoded.push(m);
            }
        }
        assert!(feed.is_empty());
        assert_eq!(decoded, msgs);
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn async_codec_rejects_oversized_frame_without_allocating() {
        use bytes::BytesMut;
        use tokio_util::codec::Decoder;

        let mut codec = FrameCodec::new();
        let mut buf = BytesMut::from(&((MAX_FRAME_SIZE as u32) + 100).to_le_bytes()[..]);
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, ProtoError::FrameTooLarge { .. }));
    }

    #[test]
    fn decode_message_rejects_trailing_bytes_and_redacts_secrets_in_debug() {
        let mut encoded = encode_message(&Message::ReleaseAll).unwrap();
        encoded.push(0xAA);
        let err = decode_message(&encoded).unwrap_err();
        assert!(matches!(err, ProtoError::TrailingBytes { count: 1 }));

        // Verify sensitive secrets are redacted in Debug output.
        let secret_psk = [0x42u8; 32];
        let secret_tok = [0x77u8; 32];
        let reply = Message::JoinReply(JoinReply::Accepted {
            space_state: SpaceState {
                space_id: Uuid::from_u128(1),
                name: "S".into(),
                owner_id: Uuid::from_u128(2),
                owner_signing_pub: [1u8; 32],
                allow_joins: true,
                has_password: false,
                members: Vec::new(),
                version: 1,
                signature: vec![0u8; 64],
            },
            member_psk: secret_psk,
        });
        let dbg_reply = format!("{reply:?}");
        assert!(dbg_reply.contains("[REDACTED]"));
        assert!(!dbg_reply.contains("66, 66, 66"));

        let ep = Message::ClipboardBulkEndpoint {
            port: 24801,
            token: secret_tok,
        };
        let dbg_ep = format!("{ep:?}");
        assert!(dbg_ep.contains("[REDACTED]"));
        assert!(!dbg_ep.contains("119, 119, 119"));
    }

    #[test]
    fn fuzz_decoders_never_panic_on_random_or_adversarial_bytes() {
        // Deterministic xorshift64 PRNG so test is reproducible and fast.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        // 1. Random arbitrary byte slices into decode_message / decode_frame / read_frame.
        for i in 0..2000usize {
            let len = (next_u64() as usize) % 256;
            let mut bytes = vec![0u8; len];
            for b in &mut bytes {
                *b = (next_u64() & 0xFF) as u8;
            }
            let _ = decode_message(&bytes);
            let _ = decode_frame(&bytes);
            let mut cursor = std::io::Cursor::new(&bytes);
            let _ = read_frame(&mut cursor);

            // Also test valid length prefix with random payload.
            if i % 2 == 0 {
                let mut framed = Vec::with_capacity(4 + bytes.len());
                framed.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                framed.extend_from_slice(&bytes);
                let _ = decode_frame(&framed);
                let mut cur = std::io::Cursor::new(&framed);
                let _ = read_frame(&mut cur);
            }
        }

        // 2. Adversarial huge-varint Vec/String length prefixes (must fail cleanly without OOM/panic).
        for variant in 0u8..=25u8 {
            let mut bomb = vec![variant];
            bomb.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F]);
            assert!(decode_message(&bomb).is_err());
        }

        // 3. Bit-flip mutations of every real Message variant.
        for msg in sample_messages() {
            let valid = encode_message(&msg).unwrap();
            for cut in 0..valid.len() {
                let _ = decode_message(&valid[..cut]);
            }
            let mut mutated = valid.clone();
            for pos in 0..mutated.len().min(64) {
                mutated[pos] ^= 0xFF;
                let _ = decode_message(&mutated);
                mutated[pos] ^= 0xFF;
            }
        }

        // 4. FrameCodec with adversarial length headers and random bytes.
        #[cfg(feature = "tokio")]
        {
            use bytes::BytesMut;
            use tokio_util::codec::Decoder;

            for bad_len in [u32::MAX, (MAX_FRAME_SIZE as u32) + 1, 0x8000_0000] {
                let mut codec = FrameCodec::new();
                let mut buf = BytesMut::from(&bad_len.to_le_bytes()[..]);
                assert!(matches!(
                    codec.decode(&mut buf),
                    Err(ProtoError::FrameTooLarge { .. })
                ));
            }
            let mut codec = FrameCodec::new();
            for _ in 0..500 {
                let len = (next_u64() as usize) % 128;
                let mut buf = BytesMut::with_capacity(4 + len);
                buf.extend_from_slice(&(len as u32).to_le_bytes());
                for _ in 0..len {
                    buf.extend_from_slice(&[(next_u64() & 0xFF) as u8]);
                }
                let _ = codec.decode(&mut buf);
            }
        }
    }
}

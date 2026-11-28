//! Bounded length-prefixed framing for companion text protocol messages.
//!
//! Callers must wrap the reader and writer in an authenticated, encrypted
//! session before using this codec on a network connection.

use std::io::{Read, Write};

use super::text_protocol::{MAX_TEXT_PAYLOAD_BYTES, TextProtocolMessage};

/// Allow protocol metadata in addition to the maximum text payload.
pub const MAX_TEXT_FRAME_BYTES: usize = MAX_TEXT_PAYLOAD_BYTES + 1024;

#[derive(Debug)]
pub enum TextFrameError {
    Io(std::io::Error),
    FrameTooLarge { actual: usize, maximum: usize },
    InvalidMessage(serde_json::Error),
}

impl std::fmt::Display for TextFrameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "text frame I/O failed: {error}"),
            Self::FrameTooLarge { actual, maximum } => {
                write!(
                    formatter,
                    "text frame is {actual} bytes; maximum is {maximum}"
                )
            }
            Self::InvalidMessage(error) => {
                write!(formatter, "invalid text protocol message: {error}")
            }
        }
    }
}

impl std::error::Error for TextFrameError {}

impl From<std::io::Error> for TextFrameError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Write one JSON message preceded by a four-byte big-endian payload length.
pub fn write_text_frame<W: Write>(
    writer: &mut W,
    message: &TextProtocolMessage,
) -> Result<(), TextFrameError> {
    let payload = serde_json::to_vec(message).map_err(TextFrameError::InvalidMessage)?;
    if payload.len() > MAX_TEXT_FRAME_BYTES {
        return Err(TextFrameError::FrameTooLarge {
            actual: payload.len(),
            maximum: MAX_TEXT_FRAME_BYTES,
        });
    }

    let length = u32::try_from(payload.len()).map_err(|_| TextFrameError::FrameTooLarge {
        actual: payload.len(),
        maximum: MAX_TEXT_FRAME_BYTES,
    })?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

/// Read exactly one bounded frame. The caller owns connection lifecycle.
pub fn read_text_frame<R: Read>(reader: &mut R) -> Result<TextProtocolMessage, TextFrameError> {
    let mut header = [0_u8; 4];
    reader.read_exact(&mut header)?;
    let length = u32::from_be_bytes(header) as usize;
    if length > MAX_TEXT_FRAME_BYTES {
        return Err(TextFrameError::FrameTooLarge {
            actual: length,
            maximum: MAX_TEXT_FRAME_BYTES,
        });
    }

    let mut payload = vec![0_u8; length];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).map_err(TextFrameError::InvalidMessage)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{MAX_TEXT_FRAME_BYTES, TextFrameError, read_text_frame, write_text_frame};
    use crate::input::text_protocol::{TextProtocolMessage, TextRequest, TextResponse};

    #[test]
    fn round_trips_unicode_request_and_response_frames() {
        let request = TextProtocolMessage::SendText(TextRequest::new(9, "繁體中文 👋"));
        let mut bytes = Vec::new();
        write_text_frame(&mut bytes, &request).expect("write request");
        assert_eq!(
            read_text_frame(&mut Cursor::new(bytes)).expect("read request"),
            request
        );

        let response = TextProtocolMessage::Result(TextResponse::accepted(9));
        let mut bytes = Vec::new();
        write_text_frame(&mut bytes, &response).expect("write response");
        assert_eq!(
            read_text_frame(&mut Cursor::new(bytes)).expect("read response"),
            response
        );
    }

    #[test]
    fn rejects_oversized_frame_before_allocating_payload() {
        let mut bytes = ((MAX_TEXT_FRAME_BYTES as u32) + 1).to_be_bytes().to_vec();
        bytes.extend_from_slice(b"ignored");
        assert!(matches!(
            read_text_frame(&mut Cursor::new(bytes)),
            Err(TextFrameError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn rejects_truncated_header_and_payload() {
        assert!(matches!(
            read_text_frame(&mut Cursor::new(vec![0, 0])),
            Err(TextFrameError::Io(_))
        ));
        assert!(matches!(
            read_text_frame(&mut Cursor::new(vec![0, 0, 0, 5, b'{'])),
            Err(TextFrameError::Io(_))
        ));
    }

    #[test]
    fn rejects_invalid_json_payload() {
        let mut bytes = 1_u32.to_be_bytes().to_vec();
        bytes.push(b'x');
        assert!(matches!(
            read_text_frame(&mut Cursor::new(bytes)),
            Err(TextFrameError::InvalidMessage(_))
        ));
    }
}

//! All the relay knows of DNS: message IDs, and framing as over TCP.

use std::io::{self, Read, Write};

/// The DNS header (RFC 1035 section 4.1.1).
const HEADER_LEN: usize = 12;

/// The largest message a frame can carry, and more than any UDP payload.
pub const MAX_LEN: usize = 0xffff;

/// A query or an answer: at least a header.
pub struct Message<'a>(&'a mut [u8]);

impl<'a> Message<'a> {
    /// `None` if `bytes` are shorter than a header.
    pub fn new(bytes: &'a mut [u8]) -> Option<Self> {
        (bytes.len() >= HEADER_LEN).then_some(Self(bytes))
    }

    pub fn id(&self) -> u16 {
        u16::from_be_bytes([self.0[0], self.0[1]])
    }

    pub fn set_id(&mut self, id: u16) {
        self.0[..2].copy_from_slice(&id.to_be_bytes());
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0
    }
}

/// Reads a frame into `buffer`: the message length as two bytes, then the
/// message (RFC 1035 section 4.2.2). `None` if `input` ends between frames.
pub fn read_frame<'b>(
    input: &mut impl Read,
    buffer: &'b mut Vec<u8>,
) -> io::Result<Option<&'b mut [u8]>> {
    let mut prefix = [0; 2];
    if input.read(&mut prefix[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut prefix[1..])?;
    // A u16: at most `MAX_LEN`, whatever the peer sends.
    buffer.resize(usize::from(u16::from_be_bytes(prefix)), 0);
    input.read_exact(buffer)?;
    Ok(Some(buffer))
}

/// Writes `message` as a frame, and flushes it.
pub fn write_frame(output: &mut impl Write, message: &[u8]) -> io::Result<()> {
    let prefix = u16::try_from(message.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "message too long to frame"))?;
    output.write_all(&prefix.to_be_bytes())?;
    output.write_all(message)?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_has_at_least_a_header() {
        assert!(Message::new(&mut [0; HEADER_LEN - 1]).is_none());
        assert!(Message::new(&mut [0; HEADER_LEN]).is_some());
    }

    #[test]
    fn the_id_is_the_first_two_bytes_big_endian() {
        let mut bytes = [0xab, 0xcd, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let mut message = Message::new(&mut bytes).unwrap();
        assert_eq!(message.id(), 0xabcd);
        message.set_id(0x1234);
        assert_eq!(
            message.as_bytes(),
            [0x12, 0x34, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
        );
    }

    #[test]
    fn a_frame_is_the_length_then_the_message() {
        let mut output = Vec::new();
        write_frame(&mut output, &[7; 0x102]).unwrap();
        assert_eq!(output[..2], [0x01, 0x02]);
        assert_eq!(output[2..], [7; 0x102]);

        let mut buffer = Vec::new();
        let mut input = output.as_slice();
        assert_eq!(
            read_frame(&mut input, &mut buffer).unwrap().unwrap(),
            [7; 0x102]
        );
        assert!(read_frame(&mut input, &mut buffer).unwrap().is_none());
    }

    #[test]
    fn a_stream_ending_inside_a_frame_is_an_error() {
        let mut buffer = Vec::new();
        for truncated in [&[0][..], &[0, 3, 1, 2]] {
            let error = read_frame(&mut &truncated[..], &mut buffer).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn a_message_too_long_to_frame_is_an_error() {
        let error = write_frame(&mut Vec::new(), &vec![0; MAX_LEN + 1]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}

use std::io::{Read, Write};

pub const WIRE_MAGIC: u32 = 0x3130_3048; // '100H' little-endian
pub const WIRE_VERSION: u16 = 1;
pub const MAX_PAYLOAD_BYTES: u32 = 4 * 1024 * 1024;

pub const MSG_HELLO: u16 = 0x0001;
pub const MSG_HELLO_ACK: u16 = 0x0002;
pub const MSG_ARENA_REGISTER: u16 = 0x0003;
pub const MSG_ARENA_ACK: u16 = 0x0004;
pub const MSG_EVENT_PUBLISH: u16 = 0x0010;
pub const MSG_EVENT_ACK: u16 = 0x0011;
pub const MSG_LIFECYCLE_SIGNAL: u16 = 0x0020;
pub const MSG_GOODBYE: u16 = 0x00FF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireHeader {
    pub magic: u32,
    pub version: u16,
    pub msg_type: u16,
    pub flags: u32,
    pub payload_length: u32,
    pub sequence_number: u64,
}

impl WireHeader {
    pub const SIZE: usize = 24;

    pub fn new(msg_type: u16, sequence_number: u64, payload_length: u32) -> Self {
        Self {
            magic: WIRE_MAGIC,
            version: WIRE_VERSION,
            msg_type,
            flags: 0,
            payload_length,
            sequence_number,
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0..4].copy_from_slice(&self.magic.to_le_bytes());
        buf[4..6].copy_from_slice(&self.version.to_le_bytes());
        buf[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        buf[8..12].copy_from_slice(&self.flags.to_le_bytes());
        buf[12..16].copy_from_slice(&self.payload_length.to_le_bytes());
        buf[16..24].copy_from_slice(&self.sequence_number.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8; Self::SIZE]) -> Result<Self, String> {
        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if magic != WIRE_MAGIC {
            return Err(format!("invalid wire magic 0x{:08x}", magic));
        }
        let version = u16::from_le_bytes([buf[4], buf[5]]);
        if version != WIRE_VERSION {
            return Err(format!("unsupported wire version {}", version));
        }
        let msg_type = u16::from_le_bytes([buf[6], buf[7]]);
        let flags = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let payload_length = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if payload_length > MAX_PAYLOAD_BYTES {
            return Err(format!("payload_length {} exceeds limit", payload_length));
        }
        let sequence_number = u64::from_le_bytes([
            buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
        ]);
        Ok(Self {
            magic,
            version,
            msg_type,
            flags,
            payload_length,
            sequence_number,
        })
    }
}

/// How long a frame, once its first byte has arrived, may take to arrive whole. A socket read
/// timeout before that first byte is idle time and is returned to the caller; after it, the rest
/// of the frame is waited for, so a slow writer never loses bytes or desynchronizes the stream.
pub const FRAME_COMPLETION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Fills `buf` from `reader`, retrying read timeouts until `deadline`.
fn fill_started<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    deadline: std::time::Instant,
    what: &str,
) -> Result<(), String> {
    let mut read = 0usize;
    while read < buf.len() {
        match reader.read(&mut buf[read..]) {
            Ok(0) => return Err(format!("unexpected EOF reading wire {}", what)),
            Ok(n) => read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout(&e) && std::time::Instant::now() < deadline => continue,
            Err(e) => return Err(format!("wire {} read error: {}", what, e)),
        }
    }
    Ok(())
}

pub fn read_wire_frame<R: Read>(reader: &mut R) -> Result<Option<(WireHeader, Vec<u8>)>, String> {
    let mut hdr_buf = [0u8; WireHeader::SIZE];
    // The first byte: EOF here is a clean close, and a timeout is idle time for the caller.
    let first = loop {
        match reader.read(&mut hdr_buf) {
            Ok(0) => return Ok(None),
            Ok(n) => break n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("wire header read error: {}", e)),
        }
    };
    let deadline = std::time::Instant::now() + FRAME_COMPLETION_DEADLINE;
    fill_started(reader, &mut hdr_buf[first..], deadline, "header")?;
    let hdr = WireHeader::from_bytes(&hdr_buf)?;
    let mut payload = vec![0u8; hdr.payload_length as usize];
    fill_started(reader, &mut payload, deadline, "payload")?;
    Ok(Some((hdr, payload)))
}

pub fn write_wire_frame<W: Write>(
    writer: &mut W,
    msg_type: u16,
    sequence_number: u64,
    payload: &[u8],
) -> Result<(), String> {
    let hdr = WireHeader::new(msg_type, sequence_number, payload.len() as u32);
    writer
        .write_all(&hdr.to_bytes())
        .map_err(|e| format!("wire header write error: {}", e))?;
    if !payload.is_empty() {
        writer
            .write_all(payload)
            .map_err(|e| format!("wire payload write error: {}", e))?;
    }
    writer
        .flush()
        .map_err(|e| format!("wire flush error: {}", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{self, Read};

    /// Hands out the given chunks one read at a time, with a read timeout between each.
    struct Trickle(VecDeque<Option<Vec<u8>>>);

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.pop_front() {
                None => Ok(0),
                Some(None) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Some(Some(mut chunk)) => {
                    let n = chunk.len().min(buf.len());
                    let rest = chunk.split_off(n);
                    buf[..n].copy_from_slice(&chunk);
                    if !rest.is_empty() {
                        self.0.push_front(Some(rest));
                    }
                    Ok(n)
                }
            }
        }
    }

    #[test]
    fn a_frame_split_by_read_timeouts_arrives_whole() {
        let mut frame = Vec::new();
        write_wire_frame(&mut frame, 7, 42, br#"{"k":"v"}"#).unwrap();
        let (a, b) = frame.split_at(5);
        let (b, c) = b.split_at(WireHeader::SIZE);
        let mut reader = Trickle(VecDeque::from([
            None, // idle before the frame: handed back to the caller
            Some(a.to_vec()),
            None,
            Some(b.to_vec()),
            None,
            Some(c.to_vec()),
        ]));
        assert!(read_wire_frame(&mut reader).is_err(), "idle timeout is returned");
        let (hdr, payload) = read_wire_frame(&mut reader).unwrap().expect("frame");
        assert_eq!((hdr.msg_type, hdr.sequence_number), (7, 42));
        assert_eq!(payload, br#"{"k":"v"}"#);
        assert!(read_wire_frame(&mut reader).unwrap().is_none(), "clean EOF after it");
    }
}

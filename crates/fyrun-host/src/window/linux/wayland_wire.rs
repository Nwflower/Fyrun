//! Native-endian Wayland words. FDs travel separately and occupy no payload bytes.
use std::io::{self, ErrorKind};

fn invalid(reason: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

pub struct Request(Vec<u8>);

impl Request {
    pub fn new(object: u32, opcode: u16) -> Self {
        Self(Vec::new()).words(&[object, opcode.into()])
    }

    pub fn words(mut self, values: &[u32]) -> Self {
        for word in values {
            self.0.extend(word.to_ne_bytes());
        }
        self
    }

    pub fn string(mut self, text: &str) -> io::Result<Self> {
        if text.len() >= u16::MAX as usize || text.contains('\0') {
            return Err(invalid("invalid Wayland string"));
        }
        self = self.words(&[text.len() as u32 + 1]);
        self.0.extend(text.as_bytes());
        self.0.push(0);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        Ok(self)
    }

    pub fn encode(mut self) -> io::Result<Vec<u8>> {
        let size = u16::try_from(self.0.len()).map_err(|_| invalid("oversized request"))?;
        self.0[6..8].copy_from_slice(&size.to_le_bytes()); // x86-64
        Ok(self.0)
    }
}

pub struct Args<'a>(pub &'a [u8]);

impl<'a> Args<'a> {
    pub fn word(&mut self) -> io::Result<u32> {
        let (bytes, rest) = self
            .0
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("short word"))?;
        self.0 = rest;
        Ok(u32::from_ne_bytes(*bytes))
    }

    pub fn signed(&mut self) -> io::Result<i32> {
        Ok(self.word()? as i32)
    }

    pub fn array(&mut self) -> io::Result<&'a [u8]> {
        let len = self.word()? as usize;
        let bytes = self
            .0
            .split_off(..len.next_multiple_of(4))
            .ok_or_else(|| invalid("short array"))?;
        Ok(&bytes[..len])
    }

    pub fn string(&mut self) -> io::Result<&'a str> {
        std::ffi::CStr::from_bytes_with_nul(self.array()?)
            .map_err(|_| invalid("invalid NUL terminator"))?
            .to_str()
            .map_err(|_| invalid("invalid UTF-8"))
    }
}

pub struct Event<'a> {
    pub object: u32,
    pub opcode: u16,
    pub args: Args<'a>,
}

/// Leave a fragmented header/body in the caller's input buffer until complete.
pub fn next<'a>(input: &mut &'a [u8]) -> io::Result<Option<Event<'a>>> {
    if input.len() < 8 {
        return Ok(None);
    }
    let mut header = Args(input);
    let object = header.word()?;
    let word = header.word()?;
    let size = (word >> 16) as usize;
    if object == 0 || size < 8 || !size.is_multiple_of(4) {
        return Err(invalid("invalid Wayland header"));
    }
    Ok(input.split_off(..size).map(|message| Event {
        object,
        opcode: word as u16,
        args: Args(&message[8..]),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_fragmentation_padding_and_fixed_point() {
        let packet = Request::new(2, 7)
            .words(&[42])
            .string("xy")
            .unwrap()
            .words(&[(-384i32) as u32, 3, 0x00ccbbaa])
            .encode()
            .unwrap();
        assert_eq!(
            &packet[..20],
            &[
                2, 0, 0, 0, 7, 0, 32, 0, 42, 0, 0, 0, 3, 0, 0, 0, 120, 121, 0, 0
            ]
        );
        for end in 0..packet.len() {
            let mut part = &packet[..end];
            assert!(next(&mut part).unwrap().is_none());
            assert_eq!(part.len(), end);
        }
        let both = packet.repeat(2);
        let mut bytes = both.as_slice();
        for _ in 0..2 {
            let event = next(&mut bytes).unwrap().unwrap();
            assert_eq!((event.object, event.opcode), (2, 7));
            let mut args = event.args;
            assert_eq!(args.word().unwrap(), 42);
            assert_eq!(args.string().unwrap(), "xy");
            assert_eq!(args.signed().unwrap(), -384);
            assert_eq!(args.array().unwrap(), [0xaa, 0xbb, 0xcc]);
            assert!(args.word().is_err());
        }
        assert!(bytes.is_empty());
    }

    #[test]
    fn malformed_wire_is_rejected() {
        for size in [0, 4, 9] {
            assert!(next(&mut &[1, 0, 0, 0, 0, 0, size, 0][..]).is_err());
        }
        assert!(next(&mut &[0, 0, 0, 0, 0, 0, 8, 0][..]).is_err());
        assert!(Args(&[2, 0, 0, 0, 65, 66, 0, 0]).string().is_err());
        assert!(Args(&[255, 255, 255, 255]).array().is_err());
        assert!(Request::new(1, 1).string("bad\0title").is_err());
    }
}

//! Independent minimal Wayland wire codec for the mock compositor test fixture.
use std::io::{self, ErrorKind};

fn invalid(reason: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

pub(super) struct Request(Vec<u8>);

impl Request {
    pub(super) fn new(object: u32, opcode: u16) -> Self {
        Self(Vec::new()).words(&[object, opcode.into()])
    }

    pub(super) fn words(mut self, values: &[u32]) -> Self {
        for word in values {
            self.0.extend(word.to_ne_bytes());
        }
        self
    }

    pub(super) fn string(mut self, text: &str) -> io::Result<Self> {
        if text.len() >= u16::MAX as usize || text.contains('\0') {
            return Err(invalid("invalid Wayland string"));
        }
        self = self.words(&[text.len() as u32 + 1]);
        self.0.extend(text.as_bytes());
        self.0.push(0);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        Ok(self)
    }

    pub(super) fn encode(mut self) -> io::Result<Vec<u8>> {
        let size = u16::try_from(self.0.len()).map_err(|_| invalid("oversized request"))?;
        self.0[6..8].copy_from_slice(&size.to_le_bytes());
        Ok(self.0)
    }
}

pub(super) struct Args<'a>(pub(super) &'a [u8]);

impl<'a> Args<'a> {
    pub(super) fn word(&mut self) -> io::Result<u32> {
        let (bytes, rest) = self
            .0
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("short word"))?;
        self.0 = rest;
        Ok(u32::from_ne_bytes(*bytes))
    }

    pub(super) fn array(&mut self) -> io::Result<&'a [u8]> {
        let len = self.word()? as usize;
        let bytes = self
            .0
            .split_off(..len.next_multiple_of(4))
            .ok_or_else(|| invalid("short array"))?;
        Ok(&bytes[..len])
    }

    pub(super) fn string(&mut self) -> io::Result<&'a str> {
        std::ffi::CStr::from_bytes_with_nul(self.array()?)
            .map_err(|_| invalid("invalid NUL terminator"))?
            .to_str()
            .map_err(|_| invalid("invalid UTF-8"))
    }
}

pub(super) struct Event {
    pub(super) object: u32,
    pub(super) opcode: u16,
}

pub(super) fn next(input: &mut &[u8]) -> io::Result<Option<Event>> {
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
    Ok(input.split_off(..size).map(|_| Event {
        object,
        opcode: word as u16,
    }))
}

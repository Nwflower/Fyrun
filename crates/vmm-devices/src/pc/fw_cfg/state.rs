use super::{FwCfg, Stream, bad_state, lock};
use crate::pc::state::{poisoned, read, write};
use std::io::{Read, Write};
use vmm_contracts::{VmStateCodec, VmmError};

impl FwCfg {
    fn snapshot(&self) -> Result<Stream, VmmError> {
        let state = lock(&self.state)?;
        if !state.paused {
            return Err(bad_state());
        }
        state.stream.clone().ok_or_else(bad_state)
    }
}
impl VmStateCodec for FwCfg {
    fn device_kind(&self) -> &'static str {
        "fw_cfg"
    }
    fn instance_id(&self) -> String {
        "fw_cfg0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        state.paused = true;
        while state.stream.is_none() {
            state = self.drained.wait(state).map_err(poisoned)?;
        }
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        if state.stream.is_none() {
            return Err(bad_state());
        }
        state.paused = false;
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<(), VmmError> {
        let s = self.snapshot()?;
        write(w, &s.selector.to_le_bytes())?;
        write(w, &s.offset.to_le_bytes())?;
        write(w, &s.high.to_le_bytes())?;
        write(w, &(s.items.len() as u16).to_le_bytes())?;
        for (key, item) in &s.items {
            write(w, &key.to_le_bytes())?;
            write(w, &[u8::from(item.writable)])?;
            write(w, &(item.bytes.len() as u32).to_le_bytes())?;
            if item.writable || *key == 0x19 {
                write(w, &item.bytes)?;
            }
        }
        Ok(())
    }
    fn load_from(&self, v: u32, r: &mut dyn Read) -> Result<(), VmmError> {
        if v != 1 {
            return Err(bad_state());
        }
        let mut s = self.snapshot()?;
        s.selector = u16::from_le_bytes(read(r)?);
        s.offset = u32::from_le_bytes(read(r)?);
        s.high = u32::from_le_bytes(read(r)?);
        if usize::from(u16::from_le_bytes(read(r)?)) != s.items.len() {
            return Err(bad_state());
        }
        for (key, item) in &mut s.items {
            if u16::from_le_bytes(read(r)?) != *key
                || read::<1>(r)? != [u8::from(item.writable)]
                || u32::from_le_bytes(read(r)?) as usize != item.bytes.len()
            {
                return Err(bad_state());
            }
            if item.writable {
                r.read_exact(std::sync::Arc::make_mut(&mut item.bytes))
                    .map_err(|e| VmmError::VmState(e.to_string()))?;
            } else if *key == 0x19 {
                let mut buffer = [0; 4096];
                for expected in item.bytes.chunks(buffer.len()) {
                    let actual = &mut buffer[..expected.len()];
                    r.read_exact(actual)
                        .map_err(|e| VmmError::VmState(e.to_string()))?;
                    if actual != expected {
                        return Err(bad_state());
                    }
                }
            }
        }
        let mut state = lock(&self.state)?;
        if !state.paused || state.stream.is_none() {
            return Err(bad_state());
        }
        state.stream = Some(s);
        Ok(())
    }
}

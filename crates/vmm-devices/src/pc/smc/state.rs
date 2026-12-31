use super::{AppleSmc, INDEX, Protocol, READ, READY};
use crate::pc::state::{bad_state, lock, read, write};
use std::io::{Read, Write};
use vmm_contracts::{VmStateCodec, VmmError};

impl VmStateCodec for AppleSmc {
    fn device_kind(&self) -> &'static str {
        "applesmc"
    }
    fn instance_id(&self) -> String {
        "smc0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        lock(&self.state)?.0 = true;
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        lock(&self.state)?.0 = false;
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<(), VmmError> {
        let (paused, s) = *lock(&self.state)?;
        if !paused {
            return Err(bad_state());
        }
        write(
            w,
            &[
                s.cmd,
                s.status,
                s.error,
                s.used,
                s.cursor,
                s.last_source,
                s.last_index,
            ],
        )?;
        write(w, &s.input)
    }
    fn load_from(&self, v: u32, r: &mut dyn Read) -> Result<(), VmmError> {
        if v != 1 {
            return Err(bad_state());
        }
        let [cmd, status, error, used, cursor, last_source, last_index] = read(r)?;
        let s = Protocol {
            cmd,
            status,
            error,
            used,
            cursor,
            last_source,
            last_index,
            input: read(r)?,
        };
        let valid = match status {
            0 if cmd == 0 => used == 0 && cursor == 0 && matches!(error, 0 | 0x81),
            0 => {
                used == 4
                    && match s.source().and_then(|id| self.osk.response(id)) {
                        Some(bytes) => error == 0 && usize::from(cursor) == bytes.len(),
                        None => cursor == 0 && error == if cmd == INDEX { 0xb8 } else { 0x84 },
                    }
            }
            8 => used == 0 && matches!(error, 0x80 | 0x82),
            12 => cmd != 0 && used == 0,
            4 => cmd != 0 && used > 0 && (cmd == READ || used < 4),
            READY => {
                used == 4
                    && error == 0
                    && s.source()
                        .and_then(|id| self.osk.response(id))
                        .is_some_and(|b| usize::from(cursor) < b.len())
            }
            _ => false,
        };
        let mut state = lock(&self.state)?;
        if !state.0
            || !valid
            || !matches!(cmd, 0 | READ | INDEX)
            || used > 4
            || (status != 0 && status != READY && cursor != 0)
            || !matches!(error, 0 | 0x80 | 0x81 | 0x82 | 0x84 | 0xb8)
            || self
                .osk
                .response(last_source)
                .and_then(|b| b.get(usize::from(last_index)))
                .is_none()
        {
            return Err(bad_state());
        }
        state.1 = s;
        Ok(())
    }
}

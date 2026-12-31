use super::*;
use vmstate::{Decoder, invalid};

fn valid_name(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && !bytes.contains(&0)
        && bytes.len() <= NAME
        && std::str::from_utf8(bytes).is_ok()
}

fn valid_event(e: &[u8], ports: u8) -> bool {
    if e.len() < 8 || le32(e) >= u32::from(ports) {
        return false;
    }
    let v = le16(&e[6..]);
    match le16(&e[4..]) {
        ADD | REMOVE => v == 0 && e.len() == 8,
        CONSOLE => le32(e) == 0 && v == 1 && e.len() == 8,
        OPEN => v <= 1 && e.len() == 8,
        RESIZE => {
            le32(e) == 0 && v == 0 && e.len() == 12 && le16(&e[8..]) != 0 && le16(&e[10..]) != 0
        }
        PORT_NAME => le32(e) != 0 && v == 0 && valid_name(&e[8..]),
        _ => false,
    }
}
impl Console {
    pub(in crate::virtio) fn encode(&self, out: &mut Vec<u8>) {
        out.extend(self.cols.to_le_bytes());
        out.extend(self.rows.to_le_bytes());
        out.push(self.ready.into());
        for p in &self.ports {
            out.extend([
                p.present as u8,
                p.ready as u8,
                p.host_open as u8,
                p.guest_open as u8,
                p.blocked as u8,
                p.name.len() as u8,
            ]);
            out.extend(p.name.as_bytes());
            out.extend((p.rx.len() as u32).to_le_bytes());
            out.extend(&p.rx);
        }
        out.push(self.events.len() as u8);
        for e in &self.events {
            out.extend((e.len() as u16).to_le_bytes());
            out.extend(e);
        }
    }
    pub(in crate::virtio) fn decode(d: &mut Decoder, ports: u8, r: &Regs) -> Result<Self> {
        let mut c = Console {
            cols: d.word()?,
            rows: d.word()?,
            ready: d.boolean()?,
            ..Console::default()
        };
        if c.cols == 0
            || c.rows == 0
            || (c.ready && (r.features & CONSOLE_MULTIPORT == 0 || r.status & DRIVER_OK == 0))
        {
            return Err(invalid());
        }
        for id in 0..ports {
            let present = d.boolean()?;
            let ready = d.boolean()?;
            let host_open = d.boolean()?;
            let guest_open = d.boolean()?;
            let blocked = d.boolean()?;
            let len = d.byte()?;
            let bytes = d.slice(usize::from(len), NAME)?;
            let name = std::str::from_utf8(bytes)
                .map_err(|_| invalid())?
                .to_owned();
            let len = d.dword()? as usize;
            if (id == 0 && !present)
                || (ready && (!present || !c.ready))
                || (guest_open && !ready)
                || (blocked && (!present || !r.queues[rx_queue(id as usize) + 1].enabled))
                || (!present && (len != 0 || host_open))
                || (if id != 0 && present {
                    !valid_name(bytes) || c.ports.iter().any(|p| p.name == name)
                } else {
                    !name.is_empty()
                })
            {
                return Err(invalid());
            }
            let rx = d.slice(len, CONSOLE_BUFFER)?.iter().copied().collect();
            c.ports.push(Port {
                present,
                ready,
                host_open,
                guest_open,
                blocked,
                name,
                rx,
            });
        }
        let n = d.byte()? as usize;
        if n > EVENTS || (n > 0 && !c.ready) {
            return Err(invalid());
        }
        for _ in 0..n {
            let len = d.word()? as usize;
            let e = d.slice(len, 8 + NAME)?;
            if !valid_event(e, ports) {
                return Err(invalid());
            }
            c.events.push_back(e.to_vec());
        }
        Ok(c)
    }
}

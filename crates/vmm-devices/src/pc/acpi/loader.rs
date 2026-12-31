use super::encode::put32;

pub(super) const TABLES: &str = "etc/acpi/tables";
pub(super) const RSDP: &str = "etc/acpi/rsdp";

pub(super) struct Loader(pub Vec<u8>);
impl Loader {
    pub fn new() -> Self {
        let mut loader = Self(Vec::new());
        for (file, align, zone) in [(TABLES, 64, 1), (RSDP, 16, 2)] {
            let mut op = record(1, file);
            put32(&mut op, 60, align);
            op[64] = zone;
            loader.0.extend(op);
        }
        loader
    }
    pub fn pointer(&mut self, file: &str, at: u32, width: u8) {
        let mut op = record(2, file);
        op[60..60 + TABLES.len()].copy_from_slice(TABLES.as_bytes());
        put32(&mut op, 116, at);
        op[120] = width;
        self.0.extend(op);
    }
    pub fn checksum(&mut self, file: &str, at: u32, start: u32, len: u32) {
        let mut op = record(3, file);
        put32(&mut op, 60, at);
        put32(&mut op, 64, start);
        put32(&mut op, 68, len);
        self.0.extend(op);
    }
}
fn record(command: u32, file: &str) -> [u8; 128] {
    let mut op = [0; 128];
    put32(&mut op, 0, command);
    op[4..4 + file.len()].copy_from_slice(file.as_bytes());
    op
}

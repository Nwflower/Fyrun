use super::*;

struct Writable(AtomicU32);

impl BlockBackend for Writable {
    fn caps(&self) -> BlockCaps {
        BlockCaps {
            format: DiskFormat::RawSparse,
            capacity_bytes: 8192,
            sector_size: 4096,
            read_only: false,
            supports_trim: false,
            supports_flush: true,
        }
    }
    fn read_at(&self, _: u64, _: &mut [u8]) -> Result<(), VmmError> {
        Err(VmmError::Storage("injected read error".into()))
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), VmmError> {
        assert_eq!(offset, 4096);
        assert_eq!(data, [[5; 2048], [7; 2048]].as_flattened());
        Ok(())
    }
    fn flush(&self) -> Result<(), VmmError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn discard(&self, _: u64, _: u64) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("discard"))
    }
}

#[test]
fn write_gathers_pages_and_flushes_with_interrupts_disabled() {
    let disk = Arc::new(Writable(AtomicU32::new(0)));
    let mut g = Guest::with_backend(disk.clone(), None);
    g.run(0, command(5, 0, CQ[1], 0x30001, 1), 0);
    g.run(0, command(1, 0, SQ[1], 0x30001, 0x10001), 0);
    g.mem.write_gpa(Gpa(0x5800), &[5; 2048]).unwrap();
    g.mem.write_gpa(Gpa(0x8000), &[7; 2048]).unwrap();
    let mut write = command(1, 1, 0x5800, 1, 0);
    write[8] = 0x8000;
    g.submit(1, write);
    assert!(!g.pending());
    g.reap(1, 1, 0);
    assert_eq!(disk.0.load(Ordering::SeqCst), 1);
    g.submit(1, command(2, 1, 0x5000, 0, 0));
    g.reap(1, 2, 6);
}

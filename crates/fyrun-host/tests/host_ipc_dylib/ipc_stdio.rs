use fyrun_host::ipc::StdioTransport;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::PathBuf,
};

#[test]
fn empty_pipe_is_pollable_then_reports_eof() {
    let (input, mut writer) = io::pipe().unwrap();
    let (mut reader, output) = io::pipe().unwrap();
    let mut stream = StdioTransport::from_pipes(input, output).unwrap();
    let mut buf = [0; 4];
    assert_eq!(
        stream.read(&mut buf).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    writer.write_all(b"abc").unwrap();
    drop(writer);
    assert_eq!(stream.read(&mut buf).unwrap(), 3);
    assert_eq!(&buf[..3], b"abc");
    assert_eq!(stream.read(&mut buf).unwrap(), 0);
    stream.write_all(b"done").unwrap();
    reader.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"done");
}
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        for name in ["input", "output"] {
            if let Err(e) = fs::remove_file(self.0.join(name))
                && e.kind() != io::ErrorKind::NotFound
            {
                eprintln!("{e}");
            }
        }
        fs::remove_dir(&self.0).unwrap();
    }
}
#[test]
fn regular_files_roundtrip_and_reach_eof() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("stdio-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let dir = Scratch(path);
    let input = dir.0.join("input");
    let output = dir.0.join("output");
    fs::write(&input, b"hello").unwrap();
    let mut stream = StdioTransport::from_files(
        File::open(input).unwrap(),
        File::create_new(&output).unwrap(),
    )
    .unwrap();
    let mut data = Vec::new();
    stream.read_to_end(&mut data).unwrap();
    assert_eq!(data, b"hello");
    stream.write_all(&data).unwrap();
    drop(stream);
    assert_eq!(fs::read(output).unwrap(), data);
}

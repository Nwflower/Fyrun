use fyrun_host::ipc::StdioTransport;
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{
    Boot, ControlServer, Machine, MachineControlHandle, Topology, X86GuestProfile,
};
use std::{
    io::{self, BufRead, BufReader, Write},
    sync::Arc,
    time::{Duration, Instant},
};

fn start() -> (ControlServer, io::PipeWriter, BufReader<io::PipeReader>) {
    let (input, writer) = io::pipe().unwrap();
    let (reader, output) = io::pipe().unwrap();
    let stream = StdioTransport::from_pipes(input, output).unwrap();
    let t = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        4 << 20,
        None,
    )
    .unwrap();
    let machine = Machine::new(t, Arc::new(MockHypervisorVm::default()), Boot::Manual).unwrap();
    let server =
        ControlServer::start_stdio_with(Arc::new(MachineControlHandle::new(machine)), stream)
            .unwrap();
    let mut reader = BufReader::new(reader);
    assert_eq!(
        line(&mut reader),
        fyrun_control::protocol::format_ready_event(std::process::id(), &[])
    );
    (server, writer, reader)
}
fn line(reader: &mut impl BufRead) -> String {
    let mut s = String::new();
    reader.read_line(&mut s).unwrap();
    s.trim_end().to_owned()
}
#[test]
fn stdio_ready_rpc_errors_and_terminal_state() {
    let (mut server, mut writer, mut reader) = start();
    writer
        .write_all(b"not-json\n{\"id\":1,\"method\":\"he")
        .unwrap();
    assert!(line(&mut reader).contains("E_INVALID_JSON"));
    writer.write_all(b"llo\"}\n").unwrap();
    assert!(line(&mut reader).contains(r#""protocol":1"#));
    for method in ["status", "forward.list"] {
        writeln!(writer, r#"{{"method":"{method}","id":2}}"#).unwrap();
        let reply = line(&mut reader);
        assert!(
            reply.contains(r#""id":2"#) && reply.contains(r#""result":"#),
            "{reply}"
        );
    }
    writeln!(
        writer,
        r#"{{"method":"shutdown","params":{{"mode":"force"}},"id":3}}"#
    )
    .unwrap();
    assert!(line(&mut reader).contains(r#""result":"#));
    assert_eq!(
        line(&mut reader),
        fyrun_control::protocol::format_stopped_event("shutdown")
    );
    server.stop().unwrap();
}
#[test]
fn stdio_eof_closes_output() {
    let (mut server, writer, mut reader) = start();
    drop(writer);
    assert_eq!(line(&mut reader), "");
    server.stop().unwrap();
}
#[test]
fn stdio_drop_joins_with_open_input() {
    let (server, writer, mut reader) = start();
    let start = Instant::now();
    drop(server);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(
        line(&mut reader),
        fyrun_control::protocol::format_stopped_event("halted")
    );
    drop(writer);
}
#[test]
fn stdio_full_output_has_a_deadline() {
    let (mut server, mut writer, _reader) = start();
    writer
        .write_all(&b"{\"method\":\"status\"}\n".repeat(180))
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let start = Instant::now();
    let result = server.stop();
    assert!(start.elapsed() < Duration::from_secs(1));
    if let Err(e) = result {
        assert!(e.to_string().contains("timed out"), "{e}");
    }
}

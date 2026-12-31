use super::*;
use crate::window::{
    ExitHotkeySpec, FirstFrameInfo, FrameSnapshot, NativeWindow, UiInputEvent, WindowConfig,
    WindowFrameSource, WindowInputSink, WindowNativeOptions,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

#[derive(Default)]
struct Guest(AtomicBool);

impl WindowFrameSource for Guest {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        self.0.load(Ordering::Acquire).then(|| FrameSnapshot {
            width: 2,
            height: 1,
            generation: 1,
            rgba: Arc::new(vec![42; 8]),
        })
    }
}

impl WindowInputSink for Guest {
    fn pointer(&self, _: u32, _: u32, _: u8) {}
    fn scroll(&self, _: i32) {}
    fn key(&self, _: u16, _: bool) {}
}

#[test]
fn fullscreen_wire_keyboard_leave_and_first_real_commit() -> Result<(), Box<dyn std::error::Error>>
{
    let guest = Arc::new(Guest::default());
    let (tx, hotkeys) = mpsc::channel();
    let (first, frames) = mpsc::channel();
    let native = NativeWindow::new(WindowNativeOptions {
        native_fullscreen: true,
        exit_hotkey: Some(ExitHotkeySpec::parse("Ctrl+F")?),
        on_exit_hotkey: Some(Box::new(move |key| {
            assert!(tx.send(key.to_owned()).is_ok())
        })),
        on_first_frame: Some(Box::new(move |info| assert!(first.send(info).is_ok()))),
    });
    let control = native.control.clone();
    let mut ui = Ui::new(
        WindowConfig {
            title: "mock".into(),
            initial_width: 4,
            initial_height: 2,
            frame_source: guest.clone(),
            input_sink: guest.clone(),
            agent_cursor: Default::default(),
            stop: Default::default(),
            on_close: Box::new(|| {}),
        },
        Default::default(),
        native,
    );
    let (socket, mut peer) = UnixStream::pair()?;
    peer.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut client = Client::new(socket);
    client.request_fullscreen(ui.native.requested())?;
    client.request_fullscreen(true)?;
    client.request_fullscreen(false)?;
    let mut packet = [0; 20];
    peer.read_exact(&mut packet)?;
    assert_eq!(
        packet,
        [
            9, 0, 0, 0, 11, 0, 12, 0, 0, 0, 0, 0, 9, 0, 0, 0, 12, 0, 8, 0
        ]
    );
    client.request_fullscreen(true)?;
    client.keyboard = Some(client.alloc()?);
    let dispatch = |client: &mut Client, ui: &mut Ui, id, op, words: &[u32]| -> io::Result<()> {
        let packet = Request::new(id, op).words(words).encode()?;
        let event =
            next(&mut packet.as_slice())?.ok_or_else(|| io::Error::other("incomplete event"))?;
        assert!(!client.dispatch(ui, event)?);
        Ok(())
    };
    dispatch(&mut client, &mut ui, TOP, 0, &[4, 2, 4, 2])?;
    dispatch(&mut client, &mut ui, XDG, 0, &[100])?;
    assert!(!control.snapshot().window_created);
    client.paint(&mut ui)?;
    let state = control.snapshot();
    assert!(state.window_created && state.fullscreen && state.hwnd.is_none());
    assert!(!state.first_frame_presented);
    assert!(frames.try_recv().is_err());
    guest.0.store(true, Ordering::Release);
    client.paint(&mut ui)?;
    assert_eq!(
        frames.try_recv()?,
        FirstFrameInfo {
            width: 2,
            height: 1,
            frame_count: 1,
            window_created: true,
            fullscreen_presented: true
        }
    );
    assert!(control.snapshot().first_frame_presented);
    dispatch(&mut client, &mut ui, TOP, 0, &[4, 2, 0])?;
    dispatch(&mut client, &mut ui, XDG, 0, &[101])?;
    dispatch(&mut client, &mut ui, 12, 0, &[])?;
    client.paint(&mut ui)?;
    assert!(!control.snapshot().fullscreen);
    assert!(frames.try_recv().is_err());

    for (key, pressed) in [(29, 1), (33, 1), (33, 1), (33, 0)] {
        dispatch(&mut client, &mut ui, 10, 3, &[1, 2, key, pressed])?;
    }
    dispatch(&mut client, &mut ui, 10, 2, &[2, 7])?;
    for pressed in [1, 0] {
        dispatch(&mut client, &mut ui, 10, 3, &[3, 4, 33, pressed])?;
    }
    assert_eq!(hotkeys.try_recv()?, "Ctrl+F");
    assert!(hotkeys.try_recv().is_err());
    ui.queue.close();
    for (code, pressed) in [(29, true), (29, false), (33, true), (33, false)] {
        assert_eq!(
            ui.queue.pop_blocking(),
            Some(UiInputEvent::Key { code, pressed })
        );
    }
    assert_eq!(ui.queue.pop_blocking(), None);
    drop(ui);
    let state = control.snapshot();
    assert!(!state.window_created && state.hwnd.is_none());
    Ok(())
}

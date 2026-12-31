use fyrun_host::window::{
    AsyncInputQueue, ExitHotkeySpec, HotkeyTracker, UiInputEvent, input::INPUT_QUEUE_CAPACITY,
};

fn ctrl(pressed: bool) -> UiInputEvent {
    UiInputEvent::Key { code: 29, pressed }
}

fn saturated_with_ctrl() -> AsyncInputQueue {
    let q = AsyncInputQueue::new();
    q.push(ctrl(true));
    for i in 1..INPUT_QUEUE_CAPACITY {
        q.push(UiInputEvent::Scroll(i as i32));
    }
    q.reset_keys();
    q.reset_keys();
    q
}

#[test]
fn focus_loss_releases_ctrl_after_a_full_fifo_even_on_close() {
    let q = saturated_with_ctrl();
    q.close();
    assert_eq!(q.pop_blocking(), Some(ctrl(true)));
    for i in 1..INPUT_QUEUE_CAPACITY {
        assert_eq!(q.pop_blocking(), Some(UiInputEvent::Scroll(i as i32)));
    }
    assert_eq!(q.pop_blocking(), Some(ctrl(false)));
    assert_eq!(q.pop_blocking(), None);
    assert_eq!(q.dropped_events(), 0);
}

#[test]
fn refocus_press_follows_pending_ctrl_release() {
    let q = saturated_with_ctrl();
    assert_eq!(q.pop_blocking(), Some(ctrl(true))); // first slot goes to the release
    assert_eq!(q.pop_blocking(), Some(UiInputEvent::Scroll(1)));
    q.push(ctrl(true));
    q.reset_keys();
    q.close();
    for i in 2..INPUT_QUEUE_CAPACITY {
        assert_eq!(q.pop_blocking(), Some(UiInputEvent::Scroll(i as i32)));
    }
    for pressed in [false, true, false] {
        assert_eq!(q.pop_blocking(), Some(ctrl(pressed)));
    }
    assert_eq!(q.pop_blocking(), None);
    assert_eq!(q.dropped_events(), 0);
}

#[test]
fn focus_reset_tracks_only_accepted_transitions_after_physical_overflow() {
    let q = AsyncInputQueue::new();
    q.push(ctrl(true));
    for i in 1..INPUT_QUEUE_CAPACITY {
        q.push(UiInputEvent::Scroll(i as i32));
    }
    q.push(ctrl(false));
    q.push(UiInputEvent::Key {
        code: 42,
        pressed: true,
    });
    q.reset_keys();
    q.close();
    assert_eq!(q.dropped_events(), 2);
    assert_eq!(q.pop_blocking(), Some(ctrl(true)));
    for i in 1..INPUT_QUEUE_CAPACITY {
        assert_eq!(q.pop_blocking(), Some(UiInputEvent::Scroll(i as i32)));
    }
    assert_eq!(q.pop_blocking(), Some(ctrl(false)));
    assert_eq!(q.pop_blocking(), None);
}

#[test]
fn parse_and_normalize_chords() {
    for (input, expected) in [
        ("Ctrl+Shift+F", "Ctrl+Shift+F"),
        ("alt+f12", "Alt+F12"),
        ("Super+Shift+Q", "Super+Shift+Q"),
        ("  sHiFt + control + f ", "Ctrl+Shift+F"),
        ("ctrl+ALT+esc", "Ctrl+Alt+Escape"),
        ("Cmd+return", "Super+Enter"),
        ("win+0", "Super+0"),
        ("meta+pause", "Super+Pause"),
    ] {
        assert_eq!(ExitHotkeySpec::parse(input).unwrap().canonical(), expected);
    }
    for spec in [
        "",
        " ",
        "F",
        "Escape",
        "Ctrl",
        "Alt+Shift",
        "Foo+F",
        "Ctrl++F",
        "+Ctrl+F",
        "Ctrl+F+",
        "Ctrl+F+F",
        "Ctrl+X+Y",
        "Ctrl+Control+F",
        "Alt+F13",
        "Ctrl+F01",
        "Shift+Unknown",
        "Ctrl+💡",
    ] {
        assert!(ExitHotkeySpec::parse(spec).is_err(), "{spec}");
    }
}

#[test]
fn physical_primary_codes() {
    for (names, first) in [
        ("1234567890", 2),
        ("QWERTYUIOP", 16),
        ("ASDFGHJKL", 30),
        ("ZXCVBNM", 44),
    ] {
        for (offset, name) in names.chars().enumerate() {
            check_key(&name.to_string(), first + offset as u16);
        }
    }
    for n in 1..=12 {
        check_key(&format!("F{n}"), if n <= 10 { 58 + n } else { 76 + n });
    }
    for (name, code) in [
        ("Escape", 1),
        ("Tab", 15),
        ("Space", 57),
        ("Enter", 28),
        ("Backspace", 14),
        ("Insert", 110),
        ("Delete", 111),
        ("Home", 102),
        ("End", 107),
        ("PageUp", 104),
        ("PageDown", 109),
        ("Pause", 119),
    ] {
        check_key(name, code);
    }
}

fn check_key(name: &str, code: u16) {
    let mut tracker = HotkeyTracker::new(ExitHotkeySpec::parse(&format!("Alt+{name}")).unwrap());
    assert!(!tracker.on_key(100, true));
    assert!(tracker.on_key(code, true), "{name}");
    assert!(tracker.on_key(code, false));
}

#[test]
fn exact_sides_repeat_and_focus_reset() {
    for (modifier, left, right) in [
        ("Ctrl", 29, 97),
        ("Alt", 56, 100),
        ("Shift", 42, 54),
        ("Super", 125, 126),
    ] {
        let mut tracker =
            HotkeyTracker::new(ExitHotkeySpec::parse(&format!("{modifier}+F")).unwrap());
        for (code, down) in [
            (left, true),
            (right, true),
            (left, false),
            (30, true),
            (30, false),
        ] {
            assert!(!tracker.on_key(code, down));
        }
        assert!(tracker.on_key(33, true));
        assert!(!tracker.on_key(33, true));
        assert!(!tracker.on_key(right, false));
        assert!(!tracker.on_key(33, true));
        assert!(tracker.on_key(33, false));
        assert!(!tracker.on_key(33, false));
        assert!(!tracker.on_key(left, true));
        assert!(tracker.on_key(33, true));
        tracker.reset();
        assert!(!tracker.on_key(33, false));
        assert!(!tracker.on_key(33, true));
        assert!(!tracker.on_key(left, true));
        assert!(!tracker.on_key(33, true));
        assert!(!tracker.on_key(33, false));
    }
    let mut tracker = HotkeyTracker::new(ExitHotkeySpec::parse("Ctrl+Shift+F").unwrap());
    for (code, down) in [
        (29, true),
        (33, true),
        (33, false),
        (54, true),
        (56, true),
        (33, true),
        (33, false),
        (56, false),
    ] {
        assert!(!tracker.on_key(code, down));
    }
    assert!(tracker.on_key(33, true));
    assert!(tracker.on_key(33, false));
}

#[cfg(windows)]
mod windows {
    use fyrun_host::window::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        mpsc,
    };
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, GWL_STYLE, GetWindowLongW, GetWindowRect, IsWindow, SendMessageW,
        WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WS_CAPTION, WS_POPUP,
    };

    struct Guest {
        ready: AtomicBool,
        frames: AtomicU64,
        keys: mpsc::Sender<(u16, bool)>,
    }

    impl WindowFrameSource for Guest {
        fn latest_frame(&self) -> Option<FrameSnapshot> {
            let generation = self.frames.fetch_add(1, SeqCst);
            Some(FrameSnapshot {
                width: 8,
                height: 6,
                generation,
                rgba: Arc::new(if self.ready.load(SeqCst) {
                    vec![42; 8 * 6 * 4]
                } else {
                    Vec::new()
                }),
            })
        }
    }
    impl WindowInputSink for Guest {
        fn pointer(&self, _: u32, _: u32, _: u8) {}
        fn scroll(&self, _: i32) {}
        fn key(&self, code: u16, pressed: bool) {
            self.keys.send((code, pressed)).unwrap();
        }
    }

    const LIMIT: Duration = Duration::from_secs(5);
    fn wait(condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < LIMIT, "window timeout");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn geometry(hwnd: HWND) -> (u32, [i32; 4]) {
        let mut rect = RECT::default();
        // SAFETY: The test owns the running window thread and rect is writable.
        unsafe {
            assert_ne!(GetWindowRect(hwnd, &mut rect), 0);
            (
                GetWindowLongW(hwnd, GWL_STYLE) as u32,
                [rect.left, rect.top, rect.right, rect.bottom],
            )
        }
    }

    fn config(guest: &Arc<Guest>) -> WindowConfig {
        WindowConfig {
            title: "Reims native display test".into(),
            initial_width: 320,
            initial_height: 240,
            frame_source: guest.clone(),
            input_sink: guest.clone(),
            agent_cursor: Default::default(),
            stop: Default::default(),
            on_close: Box::new(|| {}),
        }
    }

    #[test]
    fn shrinking_static_frame_invalidates_entire_client() {
        use windows_sys::Win32::Graphics::Gdi::GetUpdateRect;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetClientRect, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos,
        };

        struct Once(AtomicBool);
        impl WindowFrameSource for Once {
            fn latest_frame(&self) -> Option<FrameSnapshot> {
                if self.0.swap(true, SeqCst) {
                    return None;
                }
                let mut pixels = vec![0; 8 * 6 * 4];
                pixels[8 * 5 * 4..].fill(255);
                Some(FrameSnapshot {
                    width: 8,
                    height: 6,
                    generation: 1,
                    rgba: Arc::new(pixels),
                })
            }
        }

        let mut cfg = config(&Arc::new(Guest {
            ready: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            keys: mpsc::channel().0,
        }));
        cfg.frame_source = Arc::new(Once(AtomicBool::new(false)));
        let handle = Arc::new(AtomicU64::new(0));
        let created = handle.clone();
        let (tx, rx) = mpsc::channel();
        let options = WindowNativeOptions {
            on_first_frame: Some(Box::new(move |_| {
                let hwnd = handle.load(SeqCst) as HWND;
                let mut client = RECT::default();
                let mut dirty = RECT::default();
                // SAFETY: The first-blit callback runs after EndPaint on the HWND owner
                // thread. Both RECTs are writable. No queued paint can race the check.
                let result = unsafe {
                    let clean = GetUpdateRect(hwnd, &mut dirty, 0) == 0;
                    let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
                    let resized = SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 220, 160, flags);
                    let valid = GetClientRect(hwnd, &mut client);
                    let pending = GetUpdateRect(hwnd, &mut dirty, 0);
                    (clean, resized, valid, pending)
                };
                let bounds = |r: RECT| [r.left, r.top, r.right, r.bottom];
                tx.send((result, bounds(client), bounds(dirty))).unwrap();
            })),
            ..Default::default()
        };
        let window = WindowThread::spawn_with_observer(
            cfg,
            options,
            Box::new(move |event| {
                created.store(event.hwnd.unwrap_or_default(), SeqCst);
            }),
        )
        .unwrap();
        let ((clean, resized, valid, pending), client, dirty) = rx.recv_timeout(LIMIT).unwrap();
        window.stop();
        assert_eq!(window.join().unwrap(), WindowOutcome::Stopped);
        assert!(clean && resized != 0 && valid != 0);
        assert!(client[2] > 0 && client[2] < 320 && client[3] > 0 && client[3] < 240);
        assert_ne!(pending, 0, "static frame was cropped without repaint");
        assert_eq!(dirty, client);
    }

    #[test]
    fn observer_can_destroy_window_during_creation() {
        let (notify, states) = mpsc::channel();
        let guest = Arc::new(Guest {
            ready: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            keys: mpsc::channel().0,
        });
        let window = WindowThread::spawn_with_observer(
            config(&guest),
            WindowNativeOptions::default(),
            Box::new(move |event| {
                if let Some(hwnd) = event.hwnd {
                    // SAFETY: The creation observer runs on the owning UI thread with a live HWND.
                    assert_ne!(unsafe { DestroyWindow(hwnd as HWND) }, 0);
                }
                notify.send(event).unwrap();
            }),
        )
        .unwrap();
        let created = states.recv_timeout(LIMIT).unwrap();
        let destroyed = states.recv_timeout(LIMIT).unwrap();
        assert!(created.window_created && created.hwnd.is_some());
        assert!(!destroyed.window_created && destroyed.hwnd.is_none());
        assert_eq!(created.window_gen, destroyed.window_gen);
        assert_eq!(window.join().unwrap(), WindowOutcome::Closed);
        assert!(states.try_recv().is_err());
    }

    #[test]
    fn live_native_fullscreen_first_blit_hotkey_and_restore() {
        let (tx, rx) = mpsc::channel();
        let (exit, hotkeys) = mpsc::channel();
        let (keys, events) = mpsc::channel();
        let guest = Arc::new(Guest {
            ready: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            keys,
        });
        let (notify, states) = mpsc::channel();
        let window = WindowThread::spawn_with_observer(
            config(&guest),
            WindowNativeOptions {
                native_fullscreen: true,
                exit_hotkey: Some(ExitHotkeySpec::parse("ctrl+shift+f").unwrap()),
                on_first_frame: Some(Box::new(move |info| tx.send(info).unwrap())),
                on_exit_hotkey: Some(Box::new(move |name| exit.send(name.to_owned()).unwrap())),
            },
            Box::new(move |state| notify.send(state).unwrap()),
        )
        .unwrap();
        wait(|| guest.frames.load(SeqCst) >= 2);
        let state = window.presentation_state();
        assert!(state.window_created && state.fullscreen && !state.first_frame_presented);
        let window_gen = window.window_gen();
        assert!(window_gen > 0);
        let live = |fullscreen| WindowStateEvent {
            window_gen,
            window_created: true,
            fullscreen,
            hwnd: state.hwnd,
        };
        assert_eq!(states.recv_timeout(LIMIT).unwrap(), live(false));
        assert_eq!(states.recv_timeout(LIMIT).unwrap(), live(true));
        assert!(rx.try_recv().is_err());
        let hwnd = state.hwnd.unwrap() as HWND;
        let (style, fullscreen) = geometry(hwnd);
        assert_eq!(style & (WS_POPUP | WS_CAPTION), WS_POPUP);
        guest.ready.store(true, SeqCst);
        assert_eq!(
            rx.recv_timeout(LIMIT).unwrap(),
            FirstFrameInfo {
                width: 8,
                height: 6,
                frame_count: 1,
                window_created: true,
                fullscreen_presented: true,
            }
        );
        assert!(window.presentation_state().first_frame_presented);
        let send = |message, scan: isize| {
            // SAFETY: Synchronous messages to our live HWND contain no borrowed pointers.
            unsafe {
                SendMessageW(hwnd, message, 0, scan << 16);
            }
        };
        for scan in [29, 42, 33, 33] {
            send(WM_KEYDOWN, scan);
        }
        send(WM_KEYUP, 33);
        send(WM_KILLFOCUS, 0);
        send(WM_KEYDOWN, 33);
        send(WM_KEYUP, 33);
        assert_eq!(hotkeys.recv_timeout(LIMIT).unwrap(), "Ctrl+Shift+F");
        assert!(hotkeys.try_recv().is_err());
        for expected in [
            (29, true),
            (42, true),
            (29, false),
            (42, false),
            (33, true),
            (33, false),
        ] {
            assert_eq!(events.recv_timeout(LIMIT).unwrap(), expected);
        }
        window.set_fullscreen(false);
        wait(|| !window.presentation_state().fullscreen);
        let (style, windowed) = geometry(hwnd);
        assert_eq!(style & WS_CAPTION, WS_CAPTION);
        assert_ne!(windowed, fullscreen);
        window.set_fullscreen(true);
        wait(|| window.presentation_state().fullscreen);
        assert_eq!(geometry(hwnd).1, fullscreen);
        window.set_fullscreen(false);
        wait(|| !window.presentation_state().fullscreen);
        assert_eq!(geometry(hwnd).1, windowed);
        let now = guest.frames.load(SeqCst);
        wait(|| guest.frames.load(SeqCst) > now + 2);
        window.stop();
        assert_eq!(window.join().unwrap(), WindowOutcome::Stopped);
        assert_eq!(
            states.into_iter().collect::<Vec<_>>(),
            [
                live(false),
                live(true),
                live(false),
                WindowStateEvent {
                    window_gen,
                    window_created: false,
                    fullscreen: false,
                    hwnd: None,
                }
            ]
        );
        assert!(rx.try_recv().is_err());
        assert!(events.try_recv().is_err());
        // SAFETY: IsWindow only tests the numeric handle, no dereference.
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
        let recreated = WindowThread::spawn(config(&guest)).unwrap();
        wait(|| recreated.presentation_state().first_frame_presented);
        assert!(recreated.window_gen() > window_gen);
        recreated.stop();
        assert_eq!(recreated.join().unwrap(), WindowOutcome::Stopped);
    }
}

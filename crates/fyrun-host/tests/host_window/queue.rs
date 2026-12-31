//! Regression tests for the bounded asynchronous input queue (B6 contract).

use std::sync::Arc;
use std::time::Duration;

use fyrun_host::window::{AsyncInputQueue, UiInputEvent};

fn pointer(x: u32, y: u32, buttons: u8) -> UiInputEvent {
    UiInputEvent::Pointer { x, y, buttons }
}

fn button(x: u32, y: u32, buttons: u8) -> UiInputEvent {
    UiInputEvent::Button { x, y, buttons }
}

fn drain(queue: &AsyncInputQueue) -> Vec<UiInputEvent> {
    queue.close();
    let mut events = Vec::new();
    while let Some(event) = queue.pop_blocking() {
        events.push(event);
    }
    events
}

#[test]
fn coalesces_only_consecutive_pure_moves_with_same_buttons() {
    let queue = AsyncInputQueue::new();
    queue.push(pointer(1, 1, 0));
    queue.push(pointer(2, 2, 0));
    queue.push(pointer(3, 3, 0));
    queue.push(pointer(4, 4, 1));
    queue.push(pointer(5, 5, 1));
    assert_eq!(drain(&queue), vec![pointer(3, 3, 0), pointer(5, 5, 1)]);
    assert_eq!(queue.dropped_events(), 0);
}

#[test]
fn button_press_coordinate_is_never_overwritten_by_drag_moves() {
    let queue = AsyncInputQueue::new();
    queue.push(pointer(1, 1, 0));
    queue.push(button(2, 2, 1));
    queue.push(pointer(99, 99, 1));
    queue.push(pointer(100, 100, 1));
    queue.push(button(100, 100, 0));
    queue.push(pointer(120, 120, 0));
    queue.push(pointer(130, 130, 0));
    let events = drain(&queue);
    assert_eq!(
        events,
        vec![
            pointer(1, 1, 0),
            button(2, 2, 1),
            pointer(100, 100, 1),
            button(100, 100, 0),
            pointer(130, 130, 0),
        ]
    );
    assert_eq!(queue.dropped_events(), 0);
}

#[test]
fn full_queue_evicts_oldest_pure_move_before_critical_events() {
    let queue = AsyncInputQueue::new();
    queue.push(UiInputEvent::Scroll(0));
    queue.push(pointer(5, 5, 0));
    for i in 1..127 {
        queue.push(UiInputEvent::Scroll(i));
    }
    assert_eq!(queue.dropped_events(), 0);
    // Queue is full (128). A new critical event evicts the oldest pure move, not Scroll(0).
    queue.push(UiInputEvent::Scroll(999));
    let events = drain(&queue);
    assert_eq!(events.len(), 128);
    assert_eq!(events.first(), Some(&UiInputEvent::Scroll(0)));
    assert_eq!(events.last(), Some(&UiInputEvent::Scroll(999)));
    assert!(!events.contains(&pointer(5, 5, 0)));
    assert_eq!(queue.dropped_events(), 0);
}

#[test]
fn critical_flood_overflow_is_deterministic_and_counted() {
    let queue = AsyncInputQueue::new();
    for i in 0..128i32 {
        queue.push(UiInputEvent::Scroll(i));
    }
    assert_eq!(queue.dropped_events(), 0);
    queue.push(UiInputEvent::Scroll(128));
    queue.push(UiInputEvent::Scroll(129));
    queue.push(button(1, 1, 1));
    assert_eq!(queue.dropped_events(), 3);
    let events = drain(&queue);
    assert_eq!(events.len(), 128);
    // Existing critical events are preserved in order; overflow events are rejected.
    assert_eq!(events.first(), Some(&UiInputEvent::Scroll(0)));
    assert_eq!(events.last(), Some(&UiInputEvent::Scroll(127)));
    assert!(!events.contains(&UiInputEvent::Scroll(128)));
    assert!(!events.contains(&button(1, 1, 1)));

    // Closed queues reject new events without counting them as overflow.
    queue.push(UiInputEvent::Scroll(200));
    assert_eq!(queue.dropped_events(), 3);
}

#[test]
fn release_events_are_retained_in_normal_bursts() {
    let queue = AsyncInputQueue::new();
    for i in 0..25u32 {
        queue.push(pointer(i, i, 1));
        queue.push(button(i, i, 1));
        queue.push(pointer(i + 1, i + 1, 1));
        queue.push(button(i, i, 0));
    }
    queue.push(UiInputEvent::Key {
        code: 28,
        pressed: true,
    });
    queue.push(UiInputEvent::Key {
        code: 28,
        pressed: false,
    });
    let events = drain(&queue);
    assert_eq!(queue.dropped_events(), 0);
    assert_eq!(events.len(), 102);
    assert!(events.contains(&button(24, 24, 0)));
    assert!(events.contains(&UiInputEvent::Key {
        code: 28,
        pressed: false
    }));
}

#[test]
fn close_wakes_blocked_consumer() {
    let queue = Arc::new(AsyncInputQueue::new());
    let worker_queue = Arc::clone(&queue);
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let event = worker_queue.pop_blocking();
        tx.send(event).expect("send popped event");
    });
    std::thread::sleep(Duration::from_millis(30));
    queue.close();
    let received = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("close wakes blocked consumer");
    assert_eq!(received, None);
    worker.join().expect("consumer thread joins cleanly");
}

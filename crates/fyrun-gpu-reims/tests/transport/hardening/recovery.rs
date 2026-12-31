use super::{
    Call, DoorbellSite, MockEvent, NotifierHandle::Mock, PAGES, REG, Rig, VmStateCodec, VmmError,
    route,
};
use std::io::{self, Read};
use std::sync::atomic::Ordering;

#[test]
fn early_pause_failure_never_resumes_a_running_backend() {
    let r = Rig::new();
    r.enable();
    assert!(route(&r));
    let before = r.mock.events();
    for fail_unbind in [true, false] {
        r.hv.fail_unbind.store(fail_unbind, Ordering::Release);
        r.mock.refuse_quiesce(!fail_unbind);
        assert!(matches!(r.gpu.quiesce(), Err(VmmError::VmState(_))));
        r.gpu.resume().unwrap();
        assert_eq!(r.mock.events(), before);
        assert!(!r.mock.stopped());
        assert!(r.hv.matches(REG + 32, 0));
        assert!(r.hv.matches(PAGES, 8));
    }
    r.mock.refuse_quiesce(false);
    r.gpu.quiesce().unwrap();
    r.gpu.resume().unwrap();
    r.gpu.resume().unwrap();
    assert_eq!(
        &r.mock.events()[before.len()..],
        &[MockEvent::Quiesce, MockEvent::Resume]
    );
}

struct Replace<'a> {
    r: &'a Rig,
    bytes: &'a [u8],
    injected: bool,
    released_old: bool,
}

impl Read for Replace<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        // The mock reads its 512 register words after the sparse terminator.
        if !self.injected && self.bytes.len() <= 2049 {
            self.injected = true;
            let host = self.r.mock.host();
            let page = DoorbellSite::Page(0);
            // Model the adapter closing the old duplicate after any successful
            // revoke, ID replacement, or replacement of the same site/ring.
            self.released_old |= host.route_doorbell(7, page, 8, None);
            self.released_old |= host.route_doorbell(7, page, 10, Some(Mock(20)));
            self.released_old |= host.route_doorbell(11, page, 8, Some(Mock(21)));
            assert!(host.route_doorbell(12, page, 12, Some(Mock(22))));
            assert!(host.route_doorbell(12, page, 12, None));
            assert!(host.route_doorbell(13, page, 13, Some(Mock(23))));
            assert!(host.route_doorbell(14, page, 13, Some(Mock(24))));
            let other = host.clone();
            self.released_old |= std::thread::spawn(move || other.route_doorbell(7, page, 8, None))
                .join()
                .unwrap();
            assert!(self.r.hv.bells.lock().unwrap().is_empty());
        } else if !self.injected || out.len() == 1 {
            // Header and EOF reads happen outside the adapter callback window.
            self.released_old |=
                self.r
                    .mock
                    .host()
                    .route_doorbell(7, DoorbellSite::Page(0), 8, None);
        }
        self.bytes.read(out)
    }
}

#[test]
fn loader_revoke_and_replace_preserve_old_handles_until_commit() {
    let r = Rig::new();
    r.enable();
    assert!(route(&r));
    let bindings = |from: usize| {
        r.hv.calls()[from..]
            .iter()
            .filter_map(|call| match call {
                Call::Bell(desc, h) => Some((*desc, *h)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let original = bindings(0);
    assert_eq!(original.len(), 2);
    assert_eq!(original[1].1, Mock(9));
    r.gpu.quiesce().unwrap();
    let mut image = Vec::new();
    r.gpu.save_to(&mut image).unwrap();
    let valid_len = image.len();
    image.push(0xff);
    for trailing in [true, false] {
        let mut input = Replace {
            r: &r,
            bytes: &image[..valid_len + usize::from(trailing)],
            injected: false,
            released_old: false,
        };
        let start = r.hv.calls().len();
        let result = r.gpu.load_from(1, &mut input);
        assert!(input.injected);
        assert!(r.hv.bells.lock().unwrap().is_empty());
        if trailing {
            assert!(
                matches!(result, Err(VmmError::VmState(msg)) if msg.contains("trailing GPU snapshot bytes"))
            );
        } else {
            result.unwrap();
        }
        r.gpu.resume().unwrap();
        let rebound = bindings(start);
        assert!(!input.released_old);
        assert_eq!(r.hv.bells.lock().unwrap().len(), 2);
        if trailing {
            assert_eq!(rebound, original);
            assert!(r.hv.matches(PAGES, 8));
            r.gpu.quiesce().unwrap();
        } else {
            assert_eq!(rebound.len(), 2);
            assert_eq!(rebound[0], original[0]);
            assert_eq!(rebound[1].1, Mock(24));
            assert!(r.hv.matches(PAGES, 13));
            assert!(!r.hv.matches(PAGES, 8));
        }
    }
}

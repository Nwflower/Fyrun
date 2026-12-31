mod support;

mod virtio {
    use crate::support::virtio as support;
    use support::gpu as driver;
    use support::renderer;

    mod apple_compliance;
    mod fs_console;
    mod gpu;
    mod gpu_3d;
    mod input_rng;
    mod net_blk;
    mod pci_caps;
    mod sound;
    mod transport_queue;
    mod vmstate_concurrency;
    mod vsock;
}

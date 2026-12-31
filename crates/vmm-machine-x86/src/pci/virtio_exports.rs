//! Optional Q35 VirtIO exports. Only geometry and the local export's path
//! cross the detached restore boundary. BAR4 never aliases BAR0 registers.
use crate::{Machine, Result, device, pci::endpoint_state::Model, vmstate::state};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use vmm_contracts::{GuestMemory, IrqSink, MmioHandler};
use vmm_devices::{
    PciSlot,
    virtio::{
        ConsoleBackend, FsAttr, FsBackend, FsChanges, FsError, FsResult, LocalDirFsBackend,
        SendOutcome, VirtioPci,
    },
};

/// The export owns the file mapping and its contents, including during migration.
pub struct DaxWindow {
    pub size: u64,
    pub mapping: Arc<dyn MmioHandler>,
}

#[derive(Clone, Copy)]
pub struct ConsoleConfig {
    pub max_ports: u8,
    pub cols: u16,
    pub rows: u16,
}

impl Default for ConsoleConfig {
    fn default() -> Self {
        Self {
            max_ports: 1,
            cols: 80,
            rows: 25,
        }
    }
}

#[derive(Clone)]
pub(crate) struct FsModel {
    tag: String,
    queues: u32,
    pub dax: Option<u64>,
    directory: Option<(PathBuf, bool)>,
}

impl FsModel {
    pub fn decoder(
        self,
        ram: Arc<dyn GuestMemory>,
        irq: Arc<dyn IrqSink>,
        gsi: u32,
    ) -> Result<VirtioPci> {
        if let Some((root, ro)) = self.directory {
            let backend = LocalDirFsBackend::new(root, ro).map_err(state)?;
            VirtioPci::fs(ram, irq, gsi, backend, &self.tag, self.queues, self.dax)
        } else {
            VirtioPci::fs(ram, irq, gsi, Isolated, &self.tag, self.queues, self.dax)
        }
    }
}

impl Machine {
    pub fn attach_virtio_fs_dir(
        &mut self,
        tag: &str,
        root_dir: impl AsRef<Path>,
        read_only: bool,
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        self.pci.ensure_free(PciSlot::VirtioFs)?;
        let root = root_dir.as_ref().canonicalize().map_err(device)?;
        let backend = LocalDirFsBackend::new(&root, read_only).map_err(device)?;
        self.install_fs(
            backend,
            FsModel {
                tag: tag.into(),
                queues: 1,
                dax: None,
                directory: Some((root, read_only)),
            },
            None,
        )
    }

    pub fn attach_virtio_fs(
        &mut self,
        tag: &str,
        backend: impl FsBackend + 'static,
        num_queues: u32,
        dax: Option<DaxWindow>,
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        self.pci.ensure_free(PciSlot::VirtioFs)?;
        let model = FsModel {
            tag: tag.into(),
            queues: num_queues,
            dax: dax.as_ref().map(|w| w.size),
            directory: None,
        };
        self.install_fs(backend, model, dax)
    }

    fn install_fs(
        &mut self,
        backend: impl FsBackend + 'static,
        model: FsModel,
        dax: Option<DaxWindow>,
    ) -> Result<Arc<VirtioPci>> {
        let (gsi, irq) = self.pci_irq(PciSlot::VirtioFs, 0)?;
        let ctrl = VirtioPci::fs(
            self.dma_memory(),
            irq,
            gsi,
            backend,
            &model.tag,
            model.queues,
            model.dax,
        )?;
        self.install_virtio_window(gsi, ctrl, Model::Fs(model), dax)
    }

    pub fn attach_virtio_console(
        &mut self,
        backend: Arc<dyn ConsoleBackend>,
        config: ConsoleConfig,
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        let slot = PciSlot::VirtioConsole;
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let ctrl = VirtioPci::console(
            self.dma_memory(),
            irq,
            gsi,
            backend,
            config.max_ports,
            config.cols,
            config.rows,
        )?;
        self.install_virtio(gsi, ctrl, Model::Console(config))
    }
}

pub(crate) struct Isolated;
impl ConsoleBackend for Isolated {
    fn send(&self, _: u32, _: &[u8]) -> Result<SendOutcome> {
        Err(state("PCI preflight console TX"))
    }
}

// FsBackend has no clone or decoder factory. RVIO validates the transport,
// checksum and bounded blob here. Only the live backend can interpret its
// private bytes, in the quiesced commit with a complete undo image.
impl FsBackend for Isolated {
    fn restore(&mut self, _: &[u8]) -> Result<()> {
        Ok(())
    }
    fn save(&self) -> Result<Vec<u8>> {
        Err(state("PCI preflight export save"))
    }
    fn reset(&mut self) {}
    fn forget(&mut self, _: u64, _: u64) {}
    fn lookup(&mut self, _: u64, _: &str) -> FsResult<FsAttr> {
        Err(FsError::Io)
    }
    fn getattr(&self, _: u64) -> FsResult<FsAttr> {
        Err(FsError::Io)
    }
    fn setattr(&mut self, _: u64, _: FsChanges) -> FsResult<FsAttr> {
        Err(FsError::Io)
    }
    fn open(&mut self, _: u64, _: u32, _: bool) -> FsResult<u64> {
        Err(FsError::Io)
    }
    fn read(&mut self, _: u64, _: u64, _: u64, _: usize) -> FsResult<Vec<u8>> {
        Err(FsError::Io)
    }
    fn write(&mut self, _: u64, _: u64, _: u64, _: &[u8]) -> FsResult<u32> {
        Err(FsError::Io)
    }
    fn sync(&mut self, _: u64, _: u64, _: bool) -> FsResult<()> {
        Err(FsError::Io)
    }
    fn release(&mut self, _: u64, _: u64, _: bool) -> FsResult<()> {
        Err(FsError::Io)
    }
    fn readdir(
        &mut self,
        _: u64,
        _: u64,
        _: u64,
        _: usize,
        _: bool,
    ) -> FsResult<Vec<(String, FsAttr)>> {
        Err(FsError::Io)
    }
    fn mkdir(&mut self, _: u64, _: &str, _: u32) -> FsResult<FsAttr> {
        Err(FsError::Io)
    }
    fn unlink(&mut self, _: u64, _: &str, _: bool) -> FsResult<()> {
        Err(FsError::Io)
    }
    fn rename(&mut self, _: u64, _: &str, _: u64, _: &str, _: u32) -> FsResult<()> {
        Err(FsError::Io)
    }
    fn create(&mut self, _: u64, _: &str, _: u32, _: u32) -> FsResult<(FsAttr, u64)> {
        Err(FsError::Io)
    }
    fn statfs(&self) -> FsResult<[u64; 5]> {
        Err(FsError::Io)
    }
}

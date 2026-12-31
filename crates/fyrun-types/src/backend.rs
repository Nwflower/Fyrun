//! Frame and entropy providers shared by devices and host adapters.
use crate::VmmError;

type Result<T> = std::result::Result<T, VmmError>;

/// The host supplies an entropy source. Success must initialize the entire buffer.
pub trait RngBackend: Send {
    fn fill(&mut self, bytes: &mut [u8]) -> Result<()>;
}

/// Nonblocking, complete Ethernet frames without FCS. WouldBlock consumes
/// nothing. None means the host receive FIFO is currently empty.
pub trait NetBackend: Send + Sync {
    fn send(&self, frame: &[u8]) -> Result<SendOutcome>;
    fn receive(&self) -> Result<Option<Vec<u8>>>;
    fn link_up(&self) -> Result<bool>;
    fn set_mac(&self, mac: [u8; 6]) -> Result<()>;

    /// Opt in only if send_batch handles this operation atomically per frame.
    fn supports_tx_offload(&self, _offload: TxOffload) -> bool {
        false
    }

    /// Return the consumed prefix length. A short count is backpressure.
    fn send_batch(&self, frames: &[TxFrame<'_>]) -> Result<usize> {
        for (i, frame) in frames.iter().enumerate() {
            if frame.offload.is_some() {
                return Err(VmmError::Device("native TX offload missing".into()));
            }
            if self.send(frame.bytes)? == SendOutcome::WouldBlock {
                return Ok(i);
            }
        }
        Ok(frames.len())
    }

    /// Stop immediately on false or error. Set the second argument only for
    /// complete frames whose transport checksum has been verified.
    fn receive_batch(
        &self,
        limit: usize,
        deliver: &mut dyn FnMut(Vec<u8>, bool) -> Result<bool>,
    ) -> Result<()> {
        for _ in 0..limit {
            let Some(frame) = self.receive()? else { break };
            if !deliver(frame, false)? {
                break;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendOutcome {
    Sent,
    WouldBlock,
}

#[derive(Clone, Copy, Debug)]
pub struct TxFrame<'a> {
    pub bytes: &'a [u8],
    pub offload: Option<TxOffload>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxOffload {
    pub checksum_start: usize,
    pub checksum_offset: usize,
    pub tcp: Option<TcpSegmentation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TcpSegmentation {
    pub ipv6: bool,
    pub ip_start: usize,
    pub header_len: usize,
    pub mss: usize,
}

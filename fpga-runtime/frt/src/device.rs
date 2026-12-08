use crate::error::Result;

/// What the *kernel* does with a buffer, which is what decides the
/// transfers: a buffer the kernel reads has to be loaded from the host
/// first, one it writes has to be stored back.
///
/// The discriminants are the wire values; cbindgen exports this enum into
/// `c_api.h`, so tapa-lib names these same cases rather than declaring a
/// parallel enum in the host's own perspective and inverting twice.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferAccess {
    PlaceHolder = 0,
    ReadOnly = 1,
    WriteOnly = 2,
    ReadWrite = 3,
}

impl BufferAccess {
    /// The wire value, or `None` when the integer names no case.
    pub fn from_wire(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::PlaceHolder),
            1 => Some(Self::ReadOnly),
            2 => Some(Self::WriteOnly),
            3 => Some(Self::ReadWrite),
            _ => None,
        }
    }

    pub fn loads_from_host(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadWrite)
    }

    pub fn stores_to_host(self) -> bool {
        matches!(self, Self::WriteOnly | Self::ReadWrite)
    }
}

/// A stream argument the host binds, as the kernel metadata declares it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostStream {
    pub index: u32,
    pub name: String,
    /// Whether the kernel reads the stream (the host writes it).
    pub kernel_reads: bool,
    /// A PLIO of the ring of an AI Engine top's stream argument, in the PL
    /// kernel TAPA builds for the top (see `tapa_ir::RingPlio`).
    pub ring: Option<HostRing>,
}

/// The ring a [`HostStream`] is a PLIO of.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostRing {
    /// The top's argument the ring carries.
    pub arg: u32,
    /// The stream carries the frame count of a run, not the frames.
    pub count: bool,
    /// Elements in a frame.
    pub frame: u32,
}

/// Kernel lifecycle: idle, running since the enclosed instant, or finished.
#[derive(Clone, Copy)]
pub enum ExecutionState {
    Idle,
    Running(std::time::Instant),
    Finished,
}

/// How a device that runs only a design's AI Engine graph meets the host's
/// software tasks over the PLIO streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AieSimulation {
    /// The host runs only the tasks off the graph's side of the streams and
    /// closes each stream the device reads once its software producer
    /// returns; the device relays every stream while the simulator runs.
    Live,
    /// The host runs the whole design in software and binds to each stream
    /// a copy of what was pushed on it, closed once the software run ends;
    /// the device then replays the inputs and checks the outputs.
    Replay,
}

/// 64-byte read-only telemetry snapshot at `p2p_mbox + 0x40040`.
///
/// Layout matches `struct slash_p2p_mbox_status` in `slash/uapi/slash_interface.h`
/// byte-for-byte; `cbindgen` exports this struct directly into `c_api.h`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct P2pStatus {
    pub magic_version: u64,
    pub last_enqueued_seq: u64,
    pub last_consumed_seq: u64,
    pub last_completed_seq: u64,
    pub err_param_cnt: u32,
    pub err_overflow_cnt: u32,
    pub last_bresp_err_cnt: u16,
    pub pending_bresp_cnt: u16,
    pub mm2s_cmd_cnt: u8,
    pub s2mm_cmd_cnt: u8,
    pub engine_busy_flags: u16,
    pub last_e2e_cycles: u64,
    pub free_run_cycles: u64,
}

/// Configuration for opening a SLASH Compute Shell `p2p_mbox` session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct P2pConfig {
    /// Host DMA Ring size in bytes (`0` selects the 4 MiB default).
    pub ring_bytes: usize,
    /// Number of URAM pipeline slots across the 256 KiB mailbox (`0` selects 4).
    pub num_slots: u32,
}

/// Direct userspace mappings and slot capacity of an open `p2p_mbox` session.
///
/// `mbox_ptr` and `ring_ptr` are non-null on real hardware for zero-copy
/// CPU/CUDA/HIP GPU P2P, and null in `.sim.vbin` simulation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct P2pMappings {
    pub mbox_ptr: *mut u8,
    pub mbox_len: usize,
    pub ring_ptr: *mut u8,
    pub ring_len: usize,
    pub slot_bytes: u32,
}

impl Default for P2pMappings {
    fn default() -> Self {
        Self {
            mbox_ptr: std::ptr::null_mut(),
            mbox_len: 0,
            ring_ptr: std::ptr::null_mut(),
            ring_len: 0,
            slot_bytes: 0,
        }
    }
}

/// Parameters for one `p2p_mbox` submission.
#[derive(Clone, Copy, Debug)]
pub struct P2pSubmit<'a> {
    pub tx: &'a [u8],
    pub total_items: u32,
    pub tx_bytes_per_item: u32,
    pub rx_bytes_per_item: u32,
    pub dst_offset: u64,
    pub flags: u64,
    /// When `true`, rejects batches whose `total_items * tx_bytes_per_item`
    /// exceeds a single URAM slot, guaranteeing one Doorbell and one
    /// `axis_out_tlast` assertion.
    pub single_frame: bool,
}

/// Active SLASH Compute Shell `p2p_mbox` session on a [`Device`].
pub trait P2pChannel {
    /// Submit `req` over `p2p_mbox`, returning the final sequence ID.
    fn p2p_submit(&mut self, req: P2pSubmit<'_>) -> Result<u64>;

    /// Wait until `completed_seq >= target_seq` (`timeout_ns == 0` uses the
    /// default 60 s bounded timeout).
    fn p2p_wait(&mut self, target_seq: u64, timeout_ns: u64) -> Result<()>;

    /// Copy `dst.len()` bytes out of the Host DMA Ring data region starting at
    /// `src_offset`.
    fn p2p_read_ring(&mut self, src_offset: u64, dst: &mut [u8]) -> Result<()>;

    /// Read the 64-byte `p2p_mbox` diagnostic status snapshot at `+0x40040`.
    fn p2p_status(&mut self) -> Result<P2pStatus>;
}

pub trait Device: Send {
    /// The stream arguments the host binds, in argument order. A backend
    /// without host streams has none.
    fn host_streams(&self) -> Vec<HostStream> {
        Vec::new()
    }
    /// The upper task instances the device was built with inlined, whose
    /// bodies the host runs itself to bind the streams inside them; none
    /// for a device without host streams.
    fn inlined_instances(&self) -> Vec<tapa_ir::InlinedInstance> {
        Vec::new()
    }
    /// The AI Engine tasks' `async_mmap` ports whose channels are host
    /// streams; none for a device without host streams.
    fn memory_crossings(&self) -> Vec<tapa_ir::MemoryCrossing> {
        Vec::new()
    }
    /// How the device meets the host's software tasks when it runs only a
    /// design's AI Engine graph; `None` for any other device.
    fn aie_simulation(&self) -> Option<AieSimulation> {
        None
    }
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()>;
    fn set_buffer_arg(
        &mut self,
        index: u32,
        ptr: *mut u8,
        bytes: usize,
        access: BufferAccess,
    ) -> Result<()>;
    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()>;
    fn write_to_device(&mut self) -> Result<()>;
    fn read_from_device(&mut self) -> Result<()>;
    fn exec(&mut self) -> Result<()>;
    fn finish(&mut self) -> Result<()>;
    fn kill(&mut self) -> Result<()>;
    /// Whether the launched compute has completed.
    ///
    /// Contract shared by every backend: `false` until [`Self::exec`]
    /// has launched something (a fresh instance is not "finished"),
    /// `true` once the launched compute completed or the instance was
    /// killed. `frt_instance_close` relies on this to decide between
    /// a clean drop and a [`Self::kill`].
    fn is_finished(&mut self) -> Result<bool>;
    fn compute_ns(&self) -> u64;

    /// Open the SLASH `p2p_mbox` channel on this device.
    fn p2p_open(&mut self, _config: P2pConfig) -> Result<()> {
        Err(crate::error::FrtError::Vrt(
            "P2P mailbox is only supported on SLASH VBIN backends".into(),
        ))
    }

    /// Borrow the active [`P2pChannel`] session opened by [`Self::p2p_open`].
    fn p2p(&mut self) -> Result<&mut dyn P2pChannel> {
        Err(crate::error::FrtError::Vrt(
            "P2P mailbox is not open on this device".into(),
        ))
    }

    /// Query userspace mappings and URAM slot capacity of the open `p2p_mbox`
    /// session (`P2pMappings::default()` when closed or unsupported).
    fn p2p_mappings(&self) -> P2pMappings {
        P2pMappings::default()
    }
}

#[cfg(test)]
mod tests {
    use super::BufferAccess;

    #[test]
    fn wire_values_name_the_kernels_view_of_a_buffer() {
        // tapa-lib sends these through `frt_instance_set_buffer_arg_typed`
        // as plain integers; the pairing is the whole contract.
        assert_eq!(BufferAccess::from_wire(0), Some(BufferAccess::PlaceHolder));
        assert_eq!(BufferAccess::from_wire(1), Some(BufferAccess::ReadOnly));
        assert_eq!(BufferAccess::from_wire(2), Some(BufferAccess::WriteOnly));
        assert_eq!(BufferAccess::from_wire(3), Some(BufferAccess::ReadWrite));
        assert_eq!(BufferAccess::from_wire(4), None);
        assert_eq!(BufferAccess::from_wire(-1), None);
    }

    #[test]
    fn transfers_follow_what_the_kernel_does() {
        // A buffer the kernel reads has to be loaded from the host first;
        // one it writes has to be stored back.
        assert!(BufferAccess::ReadOnly.loads_from_host());
        assert!(!BufferAccess::ReadOnly.stores_to_host());
        assert!(BufferAccess::WriteOnly.stores_to_host());
        assert!(!BufferAccess::WriteOnly.loads_from_host());
        assert!(BufferAccess::ReadWrite.loads_from_host());
        assert!(BufferAccess::ReadWrite.stores_to_host());
        assert!(!BufferAccess::PlaceHolder.loads_from_host());
        assert!(!BufferAccess::PlaceHolder.stores_to_host());
    }

    #[test]
    fn p2p_status_matches_64_byte_uapi_layout() {
        assert_eq!(
            std::mem::size_of::<super::P2pStatus>(),
            64,
            "P2pStatus must match 64-byte uapi layout"
        );
    }
}

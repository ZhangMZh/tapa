//! Hardware execution of one SLASH VBIN through vrtd.

use super::api::{
    api, Api, BarFile, VrtdBuffer, ALLOC_DIR_BIDIRECTIONAL, ALLOC_DIR_DEVICE_TO_HOST,
    ALLOC_DIR_HOST_TO_DEVICE, ALLOC_TYPE_DDR, ALLOC_TYPE_HBM, ALLOC_TYPE_HBM_VNOC,
    CLOCK_REGION_BOUNDARY, CLOCK_REGION_USER, DMA_BUF_SYNC_END_READ, DMA_BUF_SYNC_END_WRITE,
    DMA_BUF_SYNC_START_READ, DMA_BUF_SYNC_START_WRITE, MM_CHANNEL_AUTO, VRTD_SOCKET,
};
use super::p2p::HwP2pMailbox;
use super::vbin::{Kernel, MemoryTarget, ShellType, Vbin};
use crate::device::{
    BufferAccess, Device, ExecutionState, P2pChannel, P2pConfig, P2pMappings, P2pStatus, P2pSubmit,
};
use crate::error::{FrtError, Result};
use frt_shm::env_non_empty;
use std::collections::BTreeMap;
use std::ffi::{c_int, CString};
use std::path::Path;
use std::ptr;
use std::time::Duration;

use super::ctrl::{ControlChannel, FINISH_TIMEOUT};

const PROGRAM_SETTLE: Duration = Duration::from_secs(1);

struct BufferBinding {
    ptr: *mut u8,
    bytes: usize,
    access: BufferAccess,
    handle: *mut VrtdBuffer,
    phys_addr: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Allocation {
    kind: u32,
    direction: u32,
    region: u64,
}

fn allocation(target: MemoryTarget, access: BufferAccess) -> Allocation {
    let (kind, region) = match target {
        MemoryTarget::Ddr => (ALLOC_TYPE_DDR, 0),
        MemoryTarget::Hbm(region) => (ALLOC_TYPE_HBM, u64::from(region)),
        MemoryTarget::HbmVnoc => (ALLOC_TYPE_HBM_VNOC, 0),
    };
    let direction = match access {
        BufferAccess::ReadOnly => ALLOC_DIR_HOST_TO_DEVICE,
        BufferAccess::WriteOnly => ALLOC_DIR_DEVICE_TO_HOST,
        BufferAccess::PlaceHolder | BufferAccess::ReadWrite => ALLOC_DIR_BIDIRECTIONAL,
    };
    Allocation {
        kind,
        direction,
        region,
    }
}

pub struct VrtDevice {
    api: &'static Api,
    fd: c_int,
    board_bdf: String,
    device_index: u32,
    shell: ShellType,
    kernel: Option<Kernel>,
    bar: Option<BarFile>,
    p2p: Option<HwP2pMailbox>,
    scalars: BTreeMap<u32, Vec<u8>>,
    buffers: BTreeMap<u32, BufferBinding>,
    execution_state: ExecutionState,
    compute_ns: u64,
}

// SAFETY: a VrtDevice is moved, never shared: all operations require &mut self
// and all native handles are exclusively owned. The host pointers obey the
// same caller-lifetime contract as XRT's raw buffer bindings.
unsafe impl Send for VrtDevice {}

fn check(rc: c_int, action: &str) -> Result<()> {
    if rc == 0 {
        return Ok(());
    }
    let name = match rc {
        1 => "BAD_LIB_CALL",
        2 => "BAD_CONN",
        3 => "BAD_REQUEST",
        4 => "INVALID_ARGUMENT",
        5 => "NOEXIST",
        6 => "INTERNAL_ERROR",
        7 => "AUTH_ERROR",
        8 => "BUSY",
        9 => "SHELL_LOCKED",
        _ => "UNKNOWN",
    };
    Err(FrtError::Vrt(format!(
        "cannot {action} (vrtd returned {name}, code {rc})"
    )))
}

fn cstring(value: &str, what: &str) -> Result<CString> {
    CString::new(value).map_err(|error| FrtError::Vrt(format!("invalid {what}: {error}")))
}

fn path_cstring(path: &Path) -> Result<CString> {
    let text = path
        .to_str()
        .ok_or_else(|| FrtError::Vrt(format!("non-UTF-8 path `{}`", path.display())))?;
    cstring(text, "VBIN member path")
}

/// Match libvrtd++'s board-level lookup: strip an optional PF function and
/// prepend the default domain to a short `BB:DD` address.
pub(super) fn normalize_bdf(bdf: &str) -> String {
    let board = bdf.rsplit_once('.').map_or(bdf, |(board, _function)| board);
    if board.matches(':').count() == 1 {
        format!("0000:{board}")
    } else {
        board.to_owned()
    }
}

impl VrtDevice {
    pub fn open(vbin: &Vbin) -> Result<Self> {
        if vbin.pdi_paths.is_empty() {
            return Err(FrtError::Vrt(
                "hardware VBIN contains no PDI to program".into(),
            ));
        }
        let requested_bdf = env_non_empty(frt_shm::env::FRT_VRT_BDF).ok_or_else(|| {
            FrtError::Vrt(format!(
                "set --vrt_bdf or {} before opening a hardware VBIN",
                frt_shm::env::FRT_VRT_BDF
            ))
        })?;
        let board_bdf = normalize_bdf(&requested_bdf);
        if board_bdf != requested_bdf {
            tracing::warn!(requested = %requested_bdf, normalized = %board_bdf, "normalized VRT board BDF");
        }
        let bdf = cstring(&board_bdf, "VRT BDF")?;
        let api = api()?;
        let socket = cstring(VRTD_SOCKET, "vrtd socket path")?;
        // SAFETY: socket is a live C string; the returned descriptor is owned
        // by the VrtDevice constructed immediately below.
        let fd = unsafe { (api.connect)(socket.as_ptr()) };
        if fd < 0 {
            return Err(FrtError::Vrt(format!(
                "cannot connect to {VRTD_SOCKET}: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut this = Self {
            api,
            fd,
            board_bdf,
            device_index: 0,
            shell: vbin.shell,
            kernel: vbin.kernel.clone(),
            bar: None,
            p2p: None,
            scalars: BTreeMap::new(),
            buffers: BTreeMap::new(),
            execution_state: ExecutionState::Idle,
            compute_ns: 0,
        };
        let mut device_index = 0;
        // SAFETY: live socket and C string; device_index points to writable
        // storage retained until the call returns.
        let rc = unsafe { (api.get_device_by_bdf)(fd, bdf.as_ptr(), &raw mut device_index) };
        check(rc, "select the requested VRT board")?;
        this.device_index = device_index;

        for pdi in &vbin.pdi_paths {
            let path = path_cstring(pdi)?;
            tracing::info!(path = %pdi.display(), device = device_index, "programming VRT PDI");
            // SAFETY: live socket and path; vrtd closes the file it opens.
            let rc = unsafe {
                (api.design_write_file)(fd, device_index, path.as_ptr(), vbin.shell as u8)
            };
            check(rc, &format!("program PDI `{}`", pdi.display()))?;
        }
        std::thread::sleep(PROGRAM_SETTLE);
        Self::program_clocks(
            api,
            fd,
            device_index,
            vbin.clock_frequency_hz,
            vbin.boundary_clock_frequency_hz,
        )?;
        if this.kernel.is_some() {
            this.bar = Some(this.open_bar()?);
        }
        Ok(this)
    }

    fn program_clocks(
        api: &Api,
        fd: c_int,
        device_index: u32,
        user_hz: u64,
        boundary_hz: Option<u64>,
    ) -> Result<()> {
        Self::program_clock_region(api, fd, device_index, CLOCK_REGION_USER, "USER", user_hz)?;
        if let Some(boundary_hz) = boundary_hz {
            Self::program_clock_region(
                api,
                fd,
                device_index,
                CLOCK_REGION_BOUNDARY,
                "HBM BOUNDARY",
                boundary_hz,
            )?;
        }
        Ok(())
    }

    fn program_clock_region(
        api: &Api,
        fd: c_int,
        device_index: u32,
        region: u32,
        label: &str,
        recorded_hz: u64,
    ) -> Result<()> {
        let recorded_hz = u32::try_from(recorded_hz).map_err(|error| {
            FrtError::Vrt(format!(
                "recorded VBIN {label} clock cannot be programmed: {error}"
            ))
        })?;
        let mut set_achieved_hz = 0;
        // SAFETY: live socket and writable output pointer.
        let rc = unsafe {
            (api.clock_set_rate_round_down)(
                fd,
                device_index,
                region,
                recorded_hz,
                &raw mut set_achieved_hz,
            )
        };
        check(rc, &format!("program the recorded {label} clock"))?;
        let mut achieved_hz = 0;
        // SAFETY: live socket and writable output pointer.
        let rc = unsafe { (api.clock_get_rate)(fd, device_index, region, &raw mut achieved_hz) };
        check(rc, &format!("read back the {label} clock"))?;
        tracing::info!(
            region,
            recorded_hz,
            achieved_hz,
            "VRT {label} clock programmed"
        );
        if set_achieved_hz != achieved_hz {
            tracing::debug!(
                region,
                set_achieved_hz,
                achieved_hz,
                "vrtd clock set/get rates differ"
            );
        }
        Ok(())
    }

    fn open_bar(&self) -> Result<BarFile> {
        let mut bar = BarFile {
            map: ptr::null_mut(),
            len: 0,
            fd: -1,
            transport: 0,
        };
        // SAFETY: live socket and a correctly laid-out output BarFile.
        let rc = unsafe { (self.api.open_bar_file)(self.fd, self.device_index, 0, &raw mut bar) };
        check(rc, "open BAR0")?;
        if bar.map.is_null() || bar.len < 4 {
            // SAFETY: open returned success, so this is its one owned mapping.
            unsafe { (self.api.close_bar_file)(&raw mut bar) };
            return Err(FrtError::Vrt(
                "vrtd returned an invalid BAR0 mapping".into(),
            ));
        }
        Ok(bar)
    }

    fn register_ptr(bar: &BarFile, absolute_address: u64) -> Result<*mut u32> {
        if !absolute_address.is_multiple_of(4) {
            return Err(FrtError::Vrt(format!(
                "BAR address {absolute_address:#x} is not 32-bit aligned"
            )));
        }
        let bar_len = u64::try_from(bar.len)
            .map_err(|error| FrtError::Vrt(format!("invalid BAR length: {error}")))?;
        if bar_len == 0 || bar.map.is_null() {
            return Err(FrtError::Vrt("BAR0 is not mapped".into()));
        }
        let offset = absolute_address % bar_len;
        if offset.checked_add(4).is_none_or(|end| end > bar_len) {
            return Err(FrtError::Vrt(format!(
                "32-bit BAR access at {absolute_address:#x} exceeds the mapping"
            )));
        }
        let offset = usize::try_from(offset)
            .map_err(|error| FrtError::Vrt(format!("invalid BAR offset: {error}")))?;
        // SAFETY: the modulo and end check put all four bytes inside the live
        // mapping; both the mapping and address are 32-bit aligned.
        Ok(unsafe { bar.map.cast::<u8>().add(offset).cast::<u32>() })
    }

    /// Resolve `offset` against the open BAR and return it with the mapped
    /// register pointer.
    fn register_access(&self, offset: u32) -> Result<(&BarFile, *mut u32)> {
        let kernel = self.kernel.as_ref().ok_or_else(|| {
            FrtError::Vrt("VRT kernel has no AXI-Lite control interface (`ap_ctrl_none`)".into())
        })?;
        let bar = self
            .bar
            .as_ref()
            .ok_or_else(|| FrtError::Vrt("BAR0 is closed".into()))?;
        let absolute = kernel
            .base_address
            .checked_add(u64::from(offset))
            .ok_or_else(|| FrtError::Vrt("kernel register address overflow".into()))?;
        let pointer = Self::register_ptr(bar, absolute)?;
        Ok((bar, pointer))
    }

    fn read_register(&self, offset: u32) -> Result<u32> {
        let (bar, pointer) = self.register_access(offset)?;
        bar.sync(DMA_BUF_SYNC_START_READ)?;
        // SAFETY: pointer is aligned, in bounds, and bracketed for a single
        // volatile MMIO read; &mut VrtDevice prevents concurrent BAR access.
        let value = unsafe { ptr::read_volatile(pointer) };
        bar.sync(DMA_BUF_SYNC_END_READ)?;
        Ok(value)
    }

    fn write_register(&self, offset: u32, value: u32) -> Result<()> {
        let (bar, pointer) = self.register_access(offset)?;
        bar.sync(DMA_BUF_SYNC_START_WRITE)?;
        // SAFETY: pointer is aligned, in bounds, and bracketed for a single
        // volatile MMIO write; &mut VrtDevice prevents concurrent BAR access.
        unsafe { ptr::write_volatile(pointer, value) };
        bar.sync(DMA_BUF_SYNC_END_WRITE)
    }

    fn close_buffer(api: &Api, index: u32, handle: *mut VrtdBuffer) {
        if handle.is_null() {
            return;
        }
        // SAFETY: handle was returned by buffer_open and is consumed exactly
        // once here; libvrtd destroys it even when the daemon close fails.
        let rc = unsafe { (api.buffer_close)(handle) };
        if rc != 0 {
            tracing::warn!(argument = index, code = rc, "failed to close a VRT buffer");
        }
    }

    fn release_native(&mut self) {
        self.p2p = None;
        for (index, binding) in &mut self.buffers {
            Self::close_buffer(
                self.api,
                *index,
                std::mem::replace(&mut binding.handle, ptr::null_mut()),
            );
        }
        if let Some(mut bar) = self.bar.take() {
            // SAFETY: the BAR is open, no register access is active, and this
            // is its one close. Buffers were released first.
            unsafe { (self.api.close_bar_file)(&raw mut bar) };
        }
        if self.fd >= 0 {
            // SAFETY: this is the owned vrtd connection, closed once after all
            // dependent native resources.
            let rc = unsafe { libc::close(self.fd) };
            if rc != 0 {
                tracing::warn!(
                    "failed to close vrtd socket: {}",
                    std::io::Error::last_os_error()
                );
            }
            self.fd = -1;
        }
    }

    fn abandon_native_for_running_kernel(&mut self) {
        // Deliberately leak the socket, BAR and buffers. Closing the socket
        // would make vrtd auto-free allocations still addressed by hardware.
        if let Some(p2p) = &mut self.p2p {
            p2p.abandon();
        }
        self.p2p = None;
        self.fd = -1;
        self.bar = None;
        for binding in self.buffers.values_mut() {
            binding.handle = ptr::null_mut();
        }
    }
}

impl ControlChannel for VrtDevice {
    const LABEL: &'static str = "VRT kernel";

    fn ctrl_write(&mut self, offset: u32, value: u32) -> Result<()> {
        self.write_register(offset, value)
    }

    fn ctrl_read(&mut self, offset: u32) -> Result<u32> {
        self.read_register(offset)
    }

    fn execution_state(&mut self) -> &mut ExecutionState {
        &mut self.execution_state
    }

    fn compute_ns(&mut self) -> &mut u64 {
        &mut self.compute_ns
    }

    fn kernel(&self) -> Option<&Kernel> {
        self.kernel.as_ref()
    }

    fn scalars(&self) -> &BTreeMap<u32, Vec<u8>> {
        &self.scalars
    }

    fn scalars_mut(&mut self) -> &mut BTreeMap<u32, Vec<u8>> {
        &mut self.scalars
    }

    fn buffer_address(&self, index: u32) -> Option<u64> {
        self.buffers.get(&index).map(|binding| binding.phys_addr)
    }
}

impl Drop for VrtDevice {
    fn drop(&mut self) {
        if matches!(self.execution_state, ExecutionState::Running(_)) {
            if let Err(error) = self.finish() {
                tracing::warn!(%error, "retaining VRT resources because a running kernel cannot be cancelled");
                self.abandon_native_for_running_kernel();
                return;
            }
        }
        self.release_native();
    }
}

impl Device for VrtDevice {
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        self.set_scalar(index, value)
    }

    fn set_buffer_arg(
        &mut self,
        index: u32,
        ptr: *mut u8,
        bytes: usize,
        access: BufferAccess,
    ) -> Result<()> {
        self.execution_state
            .ensure_not_running("change an argument", "VRT kernel")?;
        let (target, size) = self
            .require_kernel()?
            .validate_buffer_arg(index, ptr, bytes)?;
        let allocation = allocation(target, access);
        let mut handle = ptr::null_mut();
        // SAFETY: live vrtd connection and valid output pointer. No host
        // pointer crosses this call; libvrtd allocates its own DMA staging map.
        let rc = unsafe {
            (self.api.buffer_open)(
                self.fd,
                self.device_index,
                allocation.kind,
                allocation.direction,
                allocation.region,
                size,
                MM_CHANNEL_AUTO,
                &raw mut handle,
            )
        };
        check(rc, &format!("allocate buffer argument {index}"))?;
        if handle.is_null() {
            return Err(FrtError::Vrt(format!(
                "vrtd returned no buffer for argument {index}"
            )));
        }
        // SAFETY: handle is a live pinned C struct until buffer_close.
        let allocated_size = unsafe { (*handle).size };
        // SAFETY: as above; each field is copied from the live C struct.
        let phys_addr = unsafe { (*handle).phys_addr };
        // SAFETY: as above; the staging pointer remains owned by the handle.
        let staging = unsafe { (*handle).buf };
        if staging.is_null() || allocated_size < size {
            Self::close_buffer(self.api, index, handle);
            return Err(FrtError::Vrt(format!(
                "vrtd returned an invalid staging buffer for argument {index}"
            )));
        }
        let old = self.buffers.insert(
            index,
            BufferBinding {
                ptr,
                bytes,
                access,
                handle,
                phys_addr,
            },
        );
        if let Some(old) = old {
            Self::close_buffer(self.api, index, old.handle);
        }
        Ok(())
    }

    fn set_stream_arg(&mut self, index: u32, _shm_path: &str) -> Result<()> {
        Err(FrtError::Vrt(format!(
            "argument {index}: host streams are unsupported by the VRT backend"
        )))
    }

    fn write_to_device(&mut self) -> Result<()> {
        self.execution_state
            .ensure_not_running("upload buffers", "VRT kernel")?;
        for (index, binding) in &self.buffers {
            if !binding.access.loads_from_host() || binding.bytes == 0 {
                continue;
            }
            // SAFETY: the live C handle owns its staging pointer.
            let staging = unsafe { (*binding.handle).buf.cast::<u8>() };
            // SAFETY: the caller keeps ptr valid for bytes, and open validated
            // the distinct staging mapping to be at least that large.
            unsafe { ptr::copy_nonoverlapping(binding.ptr, staging, binding.bytes) };
            let size = u64::try_from(binding.bytes)
                .map_err(|error| FrtError::Vrt(format!("buffer argument {index}: {error}")))?;
            // SAFETY: live buffer; offset zero and size are within its map.
            let rc = unsafe { (self.api.buffer_sync_to_device)(binding.handle, 0, size) };
            check(rc, &format!("write buffer argument {index} to the device"))?;
        }
        Ok(())
    }

    fn read_from_device(&mut self) -> Result<()> {
        if matches!(self.execution_state, ExecutionState::Running(_)) {
            self.finish()?;
        }
        for (index, binding) in &self.buffers {
            if !binding.access.stores_to_host() || binding.bytes == 0 {
                continue;
            }
            let size = u64::try_from(binding.bytes)
                .map_err(|error| FrtError::Vrt(format!("buffer argument {index}: {error}")))?;
            // SAFETY: live buffer; offset zero and size are within its map.
            let rc = unsafe { (self.api.buffer_sync_from_device)(binding.handle, 0, size) };
            check(rc, &format!("read buffer argument {index} from the device"))?;
            // SAFETY: the live C handle owns its staging pointer.
            let staging = unsafe { (*binding.handle).buf.cast::<u8>() };
            // SAFETY: the caller keeps ptr writable for bytes, and the device
            // staging map is a distinct region of at least that size.
            unsafe { ptr::copy_nonoverlapping(staging, binding.ptr, binding.bytes) };
        }
        Ok(())
    }

    fn exec(&mut self) -> Result<()> {
        self.start()
    }

    fn finish(&mut self) -> Result<()> {
        if matches!(self.execution_state, ExecutionState::Running(_)) {
            tracing::debug!(
                timeout_seconds = FINISH_TIMEOUT.as_secs(),
                "waiting for VRT kernel"
            );
        }
        self.wait_finished(|secs| {
            let error = FrtError::Vrt(format!(
                "VRT kernel did not finish within {secs}s and cannot be cancelled"
            ));
            tracing::warn!(%error, "bounded VRT wait expired");
            error
        })
    }

    fn kill(&mut self) -> Result<()> {
        Err(FrtError::Vrt(
            "VRT has no kernel cancellation; finish is bounded and a hung kernel's buffers are retained on close"
                .into(),
        ))
    }

    fn is_finished(&mut self) -> Result<bool> {
        self.poll_finished()
    }

    fn compute_ns(&self) -> u64 {
        self.compute_ns
    }

    fn p2p_open(&mut self, config: P2pConfig) -> Result<()> {
        if self.shell != ShellType::Compute {
            return Err(FrtError::Vrt(
                "P2P mailbox requires a `slash_v80_compute` VBIN".into(),
            ));
        }
        if self.p2p.is_some() {
            return Err(FrtError::Vrt("P2P mailbox is already open".into()));
        }
        self.p2p = Some(HwP2pMailbox::open(&self.board_bdf, config)?);
        Ok(())
    }

    fn p2p(&mut self) -> Result<&mut dyn P2pChannel> {
        if self.p2p.is_none() {
            return Err(FrtError::Vrt("P2P mailbox is not open".into()));
        }
        Ok(self)
    }

    fn p2p_mappings(&self) -> P2pMappings {
        self.p2p
            .as_ref()
            .map_or_else(P2pMappings::default, HwP2pMailbox::mappings)
    }
}

impl P2pChannel for VrtDevice {
    fn p2p_submit(&mut self, req: P2pSubmit<'_>) -> Result<u64> {
        self.p2p
            .as_mut()
            .ok_or_else(|| FrtError::Vrt("P2P mailbox is not open".into()))?
            .submit(req)
    }

    fn p2p_wait(&mut self, target_seq: u64, timeout_ns: u64) -> Result<()> {
        self.p2p
            .as_mut()
            .ok_or_else(|| FrtError::Vrt("P2P mailbox is not open".into()))?
            .wait(target_seq, timeout_ns)
    }

    fn p2p_read_ring(&mut self, src_offset: u64, dst: &mut [u8]) -> Result<()> {
        self.p2p
            .as_ref()
            .ok_or_else(|| FrtError::Vrt("P2P mailbox is not open".into()))?
            .read_ring(src_offset, dst)
    }

    fn p2p_status(&mut self) -> Result<P2pStatus> {
        self.p2p
            .as_ref()
            .ok_or_else(|| FrtError::Vrt("P2P mailbox is not open".into()))?
            .status()
    }
}

#[cfg(test)]
mod tests {
    use super::{allocation, normalize_bdf, Allocation, VrtDevice};
    use crate::device::BufferAccess;
    use crate::vrt::api::{
        Api, BarFile, VrtdBuffer, ALLOC_DIR_DEVICE_TO_HOST, ALLOC_DIR_HOST_TO_DEVICE,
        ALLOC_TYPE_DDR, ALLOC_TYPE_HBM, CLOCK_REGION_BOUNDARY, CLOCK_REGION_USER,
    };
    use crate::vrt::vbin::MemoryTarget;
    use std::ffi::{c_char, c_int};
    use std::sync::Mutex;

    static CLOCK_CALLS: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

    unsafe extern "C" fn mock_connect(_path: *const c_char) -> c_int {
        0
    }
    unsafe extern "C" fn mock_get_device(_fd: c_int, _bdf: *const c_char, _out: *mut u32) -> c_int {
        0
    }
    unsafe extern "C" fn mock_design_write(
        _fd: c_int,
        _dev: u32,
        _path: *const c_char,
        _shell: u8,
    ) -> c_int {
        0
    }
    unsafe extern "C" fn mock_clock_set(
        _fd: c_int,
        _dev: u32,
        region: u32,
        hz: u32,
        achieved: *mut u32,
    ) -> c_int {
        CLOCK_CALLS.lock().expect("lock").push((region, hz));
        // SAFETY: `program_clock_region` passes a valid `&mut u32` out-pointer.
        unsafe { *achieved = hz };
        0
    }
    unsafe extern "C" fn mock_clock_get(
        _fd: c_int,
        _dev: u32,
        _region: u32,
        achieved: *mut u32,
    ) -> c_int {
        // SAFETY: `program_clock_region` passes a valid `&mut u32` out-pointer.
        unsafe { *achieved = 300_000_000 };
        0
    }
    unsafe extern "C" fn mock_open_bar(
        _fd: c_int,
        _dev: u32,
        _idx: u8,
        _out: *mut BarFile,
    ) -> c_int {
        0
    }
    unsafe extern "C" fn mock_close_bar(_bar: *mut BarFile) {}
    unsafe extern "C" fn mock_buf_open(
        _fd: c_int,
        _dev: u32,
        _kind: u32,
        _dir: u32,
        _arg: u64,
        _size: u64,
        _ch: c_int,
        _out: *mut *mut VrtdBuffer,
    ) -> c_int {
        0
    }
    unsafe extern "C" fn mock_buf_close(_buf: *mut VrtdBuffer) -> c_int {
        0
    }
    unsafe extern "C" fn mock_buf_sync(_buf: *mut VrtdBuffer, _off: u64, _len: u64) -> c_int {
        0
    }

    fn mock_api() -> Api {
        Api {
            connect: mock_connect,
            get_device_by_bdf: mock_get_device,
            design_write_file: mock_design_write,
            clock_get_rate: mock_clock_get,
            clock_set_rate_round_down: mock_clock_set,
            open_bar_file: mock_open_bar,
            close_bar_file: mock_close_bar,
            buffer_open: mock_buf_open,
            buffer_close: mock_buf_close,
            buffer_sync_to_device: mock_buf_sync,
            buffer_sync_from_device: mock_buf_sync,
        }
    }

    #[test]
    fn program_clocks_sets_user_only_on_service_and_user_then_boundary_on_compute() {
        let api = mock_api();
        CLOCK_CALLS.lock().expect("lock").clear();
        VrtDevice::program_clocks(&api, 3, 0, 285_000_000, None).expect("service clock");
        assert_eq!(
            *CLOCK_CALLS.lock().expect("lock"),
            vec![(CLOCK_REGION_USER, 285_000_000)],
        );

        CLOCK_CALLS.lock().expect("lock").clear();
        VrtDevice::program_clocks(&api, 3, 0, 285_000_000, Some(415_000_000))
            .expect("compute user + boundary clocks");
        assert_eq!(
            *CLOCK_CALLS.lock().expect("lock"),
            vec![
                (CLOCK_REGION_USER, 285_000_000),
                (CLOCK_REGION_BOUNDARY, 415_000_000),
            ],
        );
    }

    #[test]
    fn board_bdf_lookup_matches_vrtd_normalization() {
        assert_eq!(normalize_bdf("a1:00"), "0000:a1:00");
        assert_eq!(normalize_bdf("0000:a1:00.0"), "0000:a1:00");
        assert_eq!(normalize_bdf("0000:a1:00"), "0000:a1:00");
    }

    #[test]
    fn connections_choose_allocation_type_region_and_direction() {
        assert_eq!(
            allocation(MemoryTarget::Hbm(17), BufferAccess::ReadOnly),
            Allocation {
                kind: ALLOC_TYPE_HBM,
                direction: ALLOC_DIR_HOST_TO_DEVICE,
                region: 17,
            }
        );
        assert_eq!(
            allocation(MemoryTarget::Ddr, BufferAccess::WriteOnly),
            Allocation {
                kind: ALLOC_TYPE_DDR,
                direction: ALLOC_DIR_DEVICE_TO_HOST,
                region: 0,
            }
        );
    }
}

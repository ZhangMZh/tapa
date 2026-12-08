//! SLASH Compute Shell `p2p_mbox` hardware (`libslash`) and XSIM (`vpp_sim`)
//! runtime backends.
//!
//! Hardware sessions dynamically load `libslash.so.1` via [`crate::dl`] on
//! first use, resolve `/dev/slash_ctlN` from the target board's `PCIe` BDF via
//! `/sys/class/slash/` (and cross-check `slash_device_info_read`), allocate/bind
//! a Host DMA Ring on Slave Bridge entry 0, map the 260 KiB PF3 BAR4 `p2p_mbox`
//! window, verify the `SLASH_M1` magic header at `+0x40040`, and expose the
//! mapped URAM/Doorbell and Host Ring pointers for zero-copy CPU/CUDA/HIP P2P.
//!
//! Simulation sessions (`SimP2pMailbox`) require no `libslash` installation and
//! share the same `P2pConfig` / `P2pSubmit` validation while speaking the URAM
//! slotting, 64B Doorbell, and Host Ring tail-flag protocol over `SimDevice`'s
//! `ZeroMQ` `populate` / `fetch` memory interface.

use std::ffi::{c_char, c_int, c_void, CStr, CString, OsStr};
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use frt_shm::env_non_empty;

use super::api::{BarFile, DMA_BUF_SYNC_END_READ, DMA_BUF_SYNC_START_READ};
use super::ctrl::FINISH_TIMEOUT;
use super::device::normalize_bdf;
use crate::device::{P2pConfig, P2pMappings, P2pStatus, P2pSubmit};
use crate::dl::dl_sym;
use crate::error::{FrtError, Result};

pub(super) const P2P_PL_FAST_AXI_BASE: u64 = 0x0203_0000_0000;
pub(super) const P2P_MBOX_URAM_BYTES: u32 = 0x0004_0000;
pub(super) const P2P_MBOX_DB_OFFSET: u64 = 0x0004_0000;
pub(super) const P2P_MBOX_STAT_OFFSET: u64 = 0x0004_0040;
pub(super) const P2P_MBOX_MAGIC_V1: u64 = 0x534C_4153_485F_4D31;

pub(super) const P2P_HOST_RING_AXI_BASE: u64 = 0x0080_0000_0000;
pub(super) const P2P_RING_DEFAULT_BYTES: usize = 0x0040_0000;
const P2P_DEFAULT_SLOTS: u32 = 4;
const P2P_RING_MIN_BYTES: usize = 0x0001_0000;
const P2P_SIM_RING_MAX_BYTES: usize = 0x0800_0000;
const P2P_RING_TAIL_BYTES: usize = 0x1000;
const P2P_COMPLETED_DELTA: u64 = 0x40;
const P2P_ERR_DELTA: u64 = 0x80;
const P2P_MAX_RX_PER_CMD: u32 = 0x003F_FFC0;

const SLAVE_BRIDGE_TARGET_HOST_RING: u32 = 0;
const SLAVE_BRIDGE_TARGET_EXTERNAL: u32 = 1;
const SLAVE_BRIDGE_ENTRY_INDEX: u32 = 0;

const SIM_POLL_INTERVAL: Duration = Duration::from_micros(200);

const SLASH_SONAME: &str = "libslash.so.1";
const SYSFS_SLASH_CLASS_DIR: &str = "/sys/class/slash";
const SLASH_PCI_BDF_LEN: usize = 32;

#[repr(C)]
struct SlashCtldev {
    _private: [u8; 0],
}

/// `struct slash_ioctl_device_info` from `slash/uapi/slash_interface.h`.
#[repr(C)]
struct SlashDeviceInfo {
    size: u32,
    bdf: [c_char; SLASH_PCI_BDF_LEN],
    vendor_id: u16,
    device_id: u16,
    subsystem_vendor_id: u16,
    subsystem_device_id: u16,
}

/// `struct slash_host_ring_file` from `slash/ctldev.h`.
#[repr(C)]
struct SlashHostRingFile {
    map: *mut c_void,
    len: usize,
    dma_addr: u64,
    fd: c_int,
}

/// `struct slash_p2p_channel` from `slash/ctldev.h`.
#[repr(C)]
struct SlashP2pChannel {
    mbox_base: *mut u8,
    ring_base: *mut u8,
    ring_bytes: usize,
    num_slots: u32,
    slot_bytes: u32,
    next_seq: u64,
    consumed_seq_off: u64,
    completed_seq_off: u64,
    err_status_off: u64,
    doorbell_hook: *const c_void,
    hook_ctx: *mut c_void,
}

type ChunkPrepFn =
    Option<unsafe extern "C" fn(*mut c_void, *mut u8, *const u8, u32, u32, u32, u64)>;

struct SlashApi {
    ctldev_open: unsafe extern "C" fn(*const c_char) -> *mut SlashCtldev,
    ctldev_close: unsafe extern "C" fn(*mut SlashCtldev) -> c_int,
    device_info_read: unsafe extern "C" fn(*mut SlashCtldev) -> *mut SlashDeviceInfo,
    device_info_free: unsafe extern "C" fn(*mut SlashDeviceInfo),
    open_mbox: unsafe extern "C" fn(*mut SlashCtldev, c_int) -> *mut BarFile,
    bar_file_close: unsafe extern "C" fn(*mut BarFile) -> c_int,
    alloc_host_ring: unsafe extern "C" fn(*mut SlashCtldev, u64, c_int) -> *mut SlashHostRingFile,
    free_host_ring: unsafe extern "C" fn(*mut SlashHostRingFile) -> c_int,
    bind_slave_bridge:
        unsafe extern "C" fn(*mut SlashCtldev, u32, c_int, u32, *mut u64, *mut u64) -> c_int,
    channel_init:
        unsafe extern "C" fn(*mut SlashP2pChannel, *mut c_void, *mut c_void, usize, u32) -> c_int,
    submit_chunks: unsafe extern "C" fn(
        *mut SlashP2pChannel,
        *const c_void,
        u32,
        u32,
        u32,
        u64,
        u64,
        ChunkPrepFn,
        *mut c_void,
        *mut u64,
    ) -> c_int,
    wait_seq: unsafe extern "C" fn(*mut SlashP2pChannel, u64, u64) -> c_int,
}

fn slash_api() -> Result<&'static SlashApi> {
    static API: OnceLock<std::result::Result<SlashApi, String>> = OnceLock::new();
    API.get_or_init(load_slash_api)
        .as_ref()
        .map_err(|reason| FrtError::Vrt(reason.clone()))
}

fn slash_candidates(override_path: Option<&OsStr>) -> Vec<String> {
    crate::dl::candidates_with_override(override_path, [SLASH_SONAME.to_owned()])
}

fn load_slash_api() -> std::result::Result<SlashApi, String> {
    let candidates = slash_candidates(std::env::var_os(frt_shm::env::FRT_SLASH_LIBRARY).as_deref());
    let library = crate::dl::open_library(
        &candidates,
        libc::RTLD_NOW | libc::RTLD_LOCAL,
        &format!(
            "cannot load {SLASH_SONAME}; install SLASH's libslash or set {} to its path",
            frt_shm::env::FRT_SLASH_LIBRARY
        ),
    )?;
    Ok(SlashApi {
        ctldev_open: dl_sym!(library, "libslash", "slash_ctldev_open"),
        ctldev_close: dl_sym!(library, "libslash", "slash_ctldev_close"),
        device_info_read: dl_sym!(library, "libslash", "slash_device_info_read"),
        device_info_free: dl_sym!(library, "libslash", "slash_device_info_free"),
        open_mbox: dl_sym!(library, "libslash", "slash_p2p_open_mbox"),
        bar_file_close: dl_sym!(library, "libslash", "slash_bar_file_close"),
        alloc_host_ring: dl_sym!(library, "libslash", "slash_p2p_alloc_host_ring"),
        free_host_ring: dl_sym!(library, "libslash", "slash_p2p_free_host_ring"),
        bind_slave_bridge: dl_sym!(library, "libslash", "slash_p2p_bind_slave_bridge"),
        channel_init: dl_sym!(library, "libslash", "slash_p2p_channel_init"),
        submit_chunks: dl_sym!(library, "libslash", "slash_p2p_submit_chunks"),
        wait_seq: dl_sym!(library, "libslash", "slash_p2p_wait_seq"),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ResolvedP2pConfig {
    ring_bytes: usize,
    num_slots: u32,
    slot_bytes: u32,
    consumed_seq_off: u64,
}

/// Shared configuration validation for both `HwP2pMailbox` and `SimP2pMailbox`.
fn resolve_p2p_config(
    config: P2pConfig,
    max_ring_bytes: Option<usize>,
) -> Result<ResolvedP2pConfig> {
    let ring_bytes = if config.ring_bytes == 0 {
        P2P_RING_DEFAULT_BYTES
    } else {
        config.ring_bytes
    };
    let within_max = max_ring_bytes.is_none_or(|max| ring_bytes <= max);
    if ring_bytes < P2P_RING_MIN_BYTES || !within_max || !ring_bytes.is_power_of_two() {
        return Err(FrtError::Vrt(format!(
            "invalid p2p_mbox ring_bytes {ring_bytes}; expected a power of two >= {P2P_RING_MIN_BYTES}"
        )));
    }
    let num_slots = if config.num_slots == 0 {
        P2P_DEFAULT_SLOTS
    } else {
        config.num_slots
    };
    if !matches!(num_slots, 1 | 2 | 4) {
        return Err(FrtError::Vrt(format!(
            "invalid p2p_mbox num_slots {num_slots}; expected 1, 2, or 4"
        )));
    }
    let slot_bytes = P2P_MBOX_URAM_BYTES / num_slots;
    let consumed_seq_off = u64::try_from(ring_bytes - P2P_RING_TAIL_BYTES)
        .map_err(|error| FrtError::Vrt(format!("invalid p2p_mbox ring size: {error}")))?;
    Ok(ResolvedP2pConfig {
        ring_bytes,
        num_slots,
        slot_bytes,
        consumed_seq_off,
    })
}

/// Shared batch/frame validation for both `HwP2pMailbox` and `SimP2pMailbox`.
///
/// Returns `(total_tx_bytes, max_items_per_chunk)`.
fn validate_p2p_submit(
    req: &P2pSubmit<'_>,
    slot_bytes: u32,
    ring_payload_bytes: u64,
) -> Result<(usize, u32)> {
    if req.total_items == 0 || req.tx_bytes_per_item == 0 {
        return Err(FrtError::Vrt(
            "p2p_mbox submit requires non-zero total_items and tx_bytes_per_item".into(),
        ));
    }
    if (req.tx_bytes_per_item | req.rx_bytes_per_item) & 0x3F != 0 || req.dst_offset & 0x3F != 0 {
        return Err(FrtError::Vrt(
            "p2p_mbox item sizes and dst_offset must be 64-byte aligned".into(),
        ));
    }
    if req.tx_bytes_per_item > slot_bytes {
        return Err(FrtError::Vrt(format!(
            "p2p_mbox tx_bytes_per_item ({}) exceeds URAM slot size ({slot_bytes})",
            req.tx_bytes_per_item
        )));
    }
    let total_tx = usize::try_from(req.total_items)
        .ok()
        .and_then(|items| items.checked_mul(usize::try_from(req.tx_bytes_per_item).ok()?))
        .ok_or_else(|| FrtError::Vrt("p2p_mbox TX byte length overflow".into()))?;
    if req.tx.len() < total_tx {
        return Err(FrtError::Vrt(format!(
            "p2p_mbox TX slice has {} bytes, expected at least {total_tx}",
            req.tx.len()
        )));
    }
    if req.single_frame && total_tx > slot_bytes as usize {
        return Err(FrtError::Vrt(format!(
            "p2p_mbox single-frame submit of {total_tx} bytes exceeds {slot_bytes}-byte URAM slot"
        )));
    }
    let total_rx = u64::from(req.total_items)
        .checked_mul(u64::from(req.rx_bytes_per_item))
        .ok_or_else(|| FrtError::Vrt("p2p_mbox RX byte length overflow".into()))?;
    if req
        .dst_offset
        .checked_add(total_rx)
        .is_none_or(|end| end > ring_payload_bytes)
    {
        return Err(FrtError::Vrt(format!(
            "p2p_mbox RX range [{:#x}..{:#x}) exceeds ring data capacity {ring_payload_bytes:#x}",
            req.dst_offset,
            req.dst_offset.saturating_add(total_rx),
        )));
    }
    let max_by_tx = slot_bytes / req.tx_bytes_per_item;
    let max_by_rx = P2P_MAX_RX_PER_CMD
        .checked_div(req.rx_bytes_per_item)
        .unwrap_or(u32::MAX);
    let max_items_per_chunk = max_by_tx.min(max_by_rx);
    if max_items_per_chunk == 0 {
        return Err(FrtError::Vrt(
            "p2p_mbox rx_bytes_per_item exceeds maximum 4 MiB single-command RX limit".into(),
        ));
    }
    Ok((total_tx, max_items_per_chunk))
}

/// Shared Host DMA Ring read range validation, excluding the 4 KiB status tail.
fn validate_ring_read(src_offset: u64, dst_len: usize, ring_payload_bytes: u64) -> Result<usize> {
    let limit = usize::try_from(ring_payload_bytes)
        .map_err(|error| FrtError::Vrt(format!("invalid ring payload capacity: {error}")))?;
    let start = usize::try_from(src_offset)
        .map_err(|error| FrtError::Vrt(format!("invalid ring offset: {error}")))?;
    let end = start
        .checked_add(dst_len)
        .ok_or_else(|| FrtError::Vrt("ring read range overflow".into()))?;
    if end > limit {
        return Err(FrtError::Vrt(format!(
            "p2p_mbox ring read [{start}..{end}) exceeds {limit}-byte ring data capacity"
        )));
    }
    Ok(start)
}

fn effective_timeout(timeout_ns: u64) -> Duration {
    if timeout_ns == 0 {
        FINISH_TIMEOUT
    } else {
        Duration::from_nanos(timeout_ns)
    }
}

fn effective_timeout_ns(timeout_ns: u64) -> u64 {
    u64::try_from(effective_timeout(timeout_ns).as_nanos()).unwrap_or(u64::MAX)
}

fn parse_devname_from_uevent(uevent: &str) -> Option<String> {
    for line in uevent.lines() {
        if let Some(devname) = line.trim().strip_prefix("DEVNAME=") {
            if !devname.is_empty() && !devname.contains('/') {
                return Some(format!("/dev/{devname}"));
            }
        }
    }
    None
}

fn resolve_slash_ctl_in_sysfs(sysfs_class_dir: &Path, board_bdf: &str) -> Result<String> {
    let pf2_uevent = sysfs_class_dir
        .join(format!("slash_ctl_{board_bdf}.2"))
        .join("uevent");
    if let Ok(text) = std::fs::read_to_string(&pf2_uevent) {
        if let Some(path) = parse_devname_from_uevent(&text) {
            return Ok(path);
        }
    }
    let prefix = format!("slash_ctl_{board_bdf}.");
    if let Ok(entries) = std::fs::read_dir(sysfs_class_dir) {
        let mut names: Vec<_> = entries
            .filter_map(std::result::Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix))
            })
            .collect();
        names.sort_by_key(std::fs::DirEntry::file_name);
        for entry in names {
            if let Ok(text) = std::fs::read_to_string(entry.path().join("uevent")) {
                if let Some(path) = parse_devname_from_uevent(&text) {
                    return Ok(path);
                }
            }
        }
    }
    Err(FrtError::Vrt(format!(
        "cannot resolve `/dev/slash_ctl*` for board `{board_bdf}` under `{}`; \
         ensure the SLASH kernel driver is loaded or set {}",
        sysfs_class_dir.display(),
        frt_shm::env::FRT_SLASH_CTL_PATH
    )))
}

fn resolve_ctl_path(board_bdf: &str) -> Result<(String, bool)> {
    if let Some(override_path) = env_non_empty(frt_shm::env::FRT_SLASH_CTL_PATH) {
        return Ok((override_path, true));
    }
    let resolved = resolve_slash_ctl_in_sysfs(Path::new(SYSFS_SLASH_CLASS_DIR), board_bdf)?;
    Ok((resolved, false))
}

fn verify_ctldev_bdf(
    api: &SlashApi,
    ctldev: *mut SlashCtldev,
    ctl_path: &str,
    expected_board_bdf: &str,
    explicit_override: bool,
) -> Result<()> {
    // SAFETY: `ctldev` is an open SLASH control handle.
    let info = unsafe { (api.device_info_read)(ctldev) };
    if info.is_null() {
        if explicit_override {
            // Mock or custom socket transports may not implement GET_DEVICE_INFO.
            return Ok(());
        }
        return Err(FrtError::Vrt(format!(
            "cannot read PCI identity from `{ctl_path}`: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `info` was returned non-null by `slash_device_info_read`.
    let raw_bdf_chars = unsafe { (*info).bdf };
    // SAFETY: `info` is freed exactly once here.
    unsafe { (api.device_info_free)(info) };
    let raw_bdf_bytes = raw_bdf_chars.map(c_char::cast_unsigned);
    let raw_bdf = CStr::from_bytes_until_nul(&raw_bdf_bytes)
        .ok()
        .and_then(|s| s.to_str().ok())
        .map(str::to_owned);

    let actual_raw = raw_bdf.ok_or_else(|| {
        FrtError::Vrt(format!(
            "`{ctl_path}` returned a malformed PCI BDF in slash_device_info_read"
        ))
    })?;
    let actual_board = normalize_bdf(&actual_raw);
    if actual_board != expected_board_bdf {
        return Err(FrtError::Vrt(format!(
            "`{ctl_path}` belongs to PCI board `{actual_board}` (`{actual_raw}`), \
             expected `{expected_board_bdf}`"
        )));
    }
    Ok(())
}

fn decode_u16(bytes: &[u8], offset: usize) -> u16 {
    let mut raw = [0u8; 2];
    raw.copy_from_slice(&bytes[offset..offset + 2]);
    u16::from_le_bytes(raw)
}

fn decode_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut raw = [0u8; 4];
    raw.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_le_bytes(raw)
}

fn decode_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(raw)
}

pub(super) fn decode_status(bytes: &[u8]) -> Result<P2pStatus> {
    if bytes.len() < 64 {
        return Err(FrtError::Vrt(format!(
            "p2p_mbox status read returned {} bytes, expected 64",
            bytes.len()
        )));
    }
    Ok(P2pStatus {
        magic_version: decode_u64(bytes, 0x00),
        last_enqueued_seq: decode_u64(bytes, 0x08),
        last_consumed_seq: decode_u64(bytes, 0x10),
        last_completed_seq: decode_u64(bytes, 0x18),
        err_param_cnt: decode_u32(bytes, 0x20),
        err_overflow_cnt: decode_u32(bytes, 0x24),
        last_bresp_err_cnt: decode_u16(bytes, 0x28),
        pending_bresp_cnt: decode_u16(bytes, 0x2A),
        mm2s_cmd_cnt: bytes[0x2C],
        s2mm_cmd_cnt: bytes[0x2D],
        engine_busy_flags: decode_u16(bytes, 0x2E),
        last_e2e_cycles: decode_u64(bytes, 0x30),
        free_run_cycles: decode_u64(bytes, 0x38),
    })
}

fn verify_magic(status: &P2pStatus) -> Result<()> {
    if status.magic_version != P2P_MBOX_MAGIC_V1 {
        return Err(FrtError::Vrt(format!(
            "p2p_mbox magic mismatch at +0x40040: read {:#018x}, expected {P2P_MBOX_MAGIC_V1:#018x} (`SLASH_M1`); ensure the VBIN was linked for `slash_v80_compute` with `stream_connect=p2p_mbox...`",
            status.magic_version
        )));
    }
    Ok(())
}

/// 64-byte hardware Doorbell descriptor written to `p2p_mbox + 0x40000`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct P2pDoorbell {
    pub slot_byte_offset: u32,
    pub tx_bytes: u32,
    pub rx_bytes: u32,
    pub item_count: u32,
    pub dst_byte_offset: u64,
    pub flag_byte_offset: u64,
    pub flags: u64,
    pub consumed_offset: u64,
    pub err_flag_offset: u64,
    pub seq_id: u64,
}

impl P2pDoorbell {
    pub(super) fn to_bytes(self) -> [u8; 64] {
        let mut out = [0u8; 64];
        out[0x00..0x04].copy_from_slice(&self.slot_byte_offset.to_le_bytes());
        out[0x04..0x08].copy_from_slice(&self.tx_bytes.to_le_bytes());
        out[0x08..0x0C].copy_from_slice(&self.rx_bytes.to_le_bytes());
        out[0x0C..0x10].copy_from_slice(&self.item_count.to_le_bytes());
        out[0x10..0x18].copy_from_slice(&self.dst_byte_offset.to_le_bytes());
        out[0x18..0x20].copy_from_slice(&self.flag_byte_offset.to_le_bytes());
        out[0x20..0x28].copy_from_slice(&self.flags.to_le_bytes());
        out[0x28..0x30].copy_from_slice(&self.consumed_offset.to_le_bytes());
        out[0x30..0x38].copy_from_slice(&self.err_flag_offset.to_le_bytes());
        out[0x38..0x40].copy_from_slice(&self.seq_id.to_le_bytes());
        out
    }
}

/// Hardware `p2p_mbox` session backed by `libslash.so.1` over `/dev/slash_ctlN`.
pub(super) struct HwP2pMailbox {
    api: &'static SlashApi,
    ctldev: *mut SlashCtldev,
    mbox: *mut BarFile,
    ring: *mut SlashHostRingFile,
    slave_bridge_bound: bool,
    channel: Box<SlashP2pChannel>,
}

// SAFETY: `HwP2pMailbox` is owned exclusively by `VrtDevice` behind `&mut self`.
unsafe impl Send for HwP2pMailbox {}

impl HwP2pMailbox {
    pub(super) fn open(board_bdf: &str, config: P2pConfig) -> Result<Self> {
        let resolved = resolve_p2p_config(config, None)?;
        let api = slash_api()?;
        let (ctl_path, explicit_override) = resolve_ctl_path(board_bdf)?;
        let ctl_cstr = CString::new(ctl_path.as_str()).map_err(|error| {
            FrtError::Vrt(format!("invalid SLASH control device path: {error}"))
        })?;
        // SAFETY: `ctl_cstr` is a valid NUL-terminated string.
        let ctldev = unsafe { (api.ctldev_open)(ctl_cstr.as_ptr()) };
        if ctldev.is_null() {
            return Err(FrtError::Vrt(format!(
                "cannot open SLASH control device `{ctl_path}`: {}",
                std::io::Error::last_os_error()
            )));
        }

        let mut this = Self {
            api,
            ctldev,
            mbox: ptr::null_mut(),
            ring: ptr::null_mut(),
            slave_bridge_bound: false,
            channel: Box::new(SlashP2pChannel {
                mbox_base: ptr::null_mut(),
                ring_base: ptr::null_mut(),
                ring_bytes: 0,
                num_slots: 0,
                slot_bytes: 0,
                next_seq: 0,
                consumed_seq_off: 0,
                completed_seq_off: 0,
                err_status_off: 0,
                doorbell_hook: ptr::null(),
                hook_ctx: ptr::null_mut(),
            }),
        };

        verify_ctldev_bdf(api, this.ctldev, &ctl_path, board_bdf, explicit_override)?;

        // SAFETY: `this.ctldev` is live and `resolved.ring_bytes` is a validated power of two.
        let ring = unsafe {
            (api.alloc_host_ring)(this.ctldev, resolved.ring_bytes as u64, libc::O_CLOEXEC)
        };
        if ring.is_null() {
            return Err(FrtError::Vrt(format!(
                "cannot allocate SLASH P2P Host DMA Ring on `{ctl_path}`: {}",
                std::io::Error::last_os_error()
            )));
        }
        this.ring = ring;

        // SAFETY: `ring` was returned non-null by `slash_p2p_alloc_host_ring`.
        let ring_fd = unsafe { (*ring).fd };
        // SAFETY: `ring` is live and non-null.
        let ring_map = unsafe { (*ring).map };
        // SAFETY: `ring` is live and non-null.
        let ring_len = unsafe { (*ring).len };
        if ring_map.is_null() || ring_len < P2P_RING_MIN_BYTES {
            return Err(FrtError::Vrt(
                "libslash returned an invalid Host DMA Ring mapping".into(),
            ));
        }

        let mut bus_addr = 0u64;
        let mut win_bytes = 0u64;
        // SAFETY: `this.ctldev` and `ring_fd` are live; output pointers are valid stack locals.
        let bind_rc = unsafe {
            (api.bind_slave_bridge)(
                this.ctldev,
                SLAVE_BRIDGE_TARGET_HOST_RING,
                ring_fd,
                SLAVE_BRIDGE_ENTRY_INDEX,
                &raw mut bus_addr,
                &raw mut win_bytes,
            )
        };
        if bind_rc != 0 {
            return Err(FrtError::Vrt(format!(
                "cannot bind Host DMA Ring to Slave Bridge entry {SLAVE_BRIDGE_ENTRY_INDEX}: {}",
                std::io::Error::last_os_error()
            )));
        }
        this.slave_bridge_bound = true;

        // SAFETY: `this.ctldev` is live.
        let mbox = unsafe { (api.open_mbox)(this.ctldev, libc::O_CLOEXEC) };
        if mbox.is_null() {
            return Err(FrtError::Vrt(format!(
                "cannot map PF3 BAR4 p2p_mbox on `{ctl_path}`: {}",
                std::io::Error::last_os_error()
            )));
        }
        this.mbox = mbox;

        // SAFETY: `mbox` was returned non-null by `slash_p2p_open_mbox`.
        let mbox_map = unsafe { (*mbox).map };
        // SAFETY: `mbox` is live and non-null.
        let mbox_len = unsafe { (*mbox).len };
        if mbox_map.is_null() || mbox_len < (P2P_MBOX_STAT_OFFSET as usize + 64) {
            return Err(FrtError::Vrt(
                "libslash returned a truncated PF3 BAR4 p2p_mbox mapping".into(),
            ));
        }

        let status = this.status()?;
        verify_magic(&status)?;

        let channel_ptr: *mut SlashP2pChannel = &raw mut *this.channel;
        // SAFETY: `channel_ptr`, `mbox_map`, and `ring_map` remain valid for `this`'s lifetime.
        let init_rc = unsafe {
            (api.channel_init)(
                channel_ptr,
                mbox_map,
                ring_map,
                ring_len,
                resolved.num_slots,
            )
        };
        if init_rc != 0 {
            return Err(FrtError::Vrt(format!(
                "slash_p2p_channel_init(ring_bytes={ring_len}, num_slots={}) failed: {}",
                resolved.num_slots,
                std::io::Error::last_os_error()
            )));
        }
        Ok(this)
    }

    pub(super) fn submit(&mut self, req: P2pSubmit<'_>) -> Result<u64> {
        let _ = validate_p2p_submit(&req, self.channel.slot_bytes, self.channel.consumed_seq_off)?;
        let mut final_seq = 0u64;
        let channel_ptr: *mut SlashP2pChannel = &raw mut *self.channel;
        // SAFETY: `channel_ptr` is initialized, `validate_p2p_submit` checked `req.tx.len()`,
        // and `final_seq` is a writable stack output.
        let rc = unsafe {
            (self.api.submit_chunks)(
                channel_ptr,
                req.tx.as_ptr().cast::<c_void>(),
                req.total_items,
                req.tx_bytes_per_item,
                req.rx_bytes_per_item,
                req.dst_offset,
                req.flags,
                None,
                ptr::null_mut(),
                &raw mut final_seq,
            )
        };
        if rc != 0 {
            return Err(FrtError::Vrt(format!(
                "slash_p2p_submit_chunks failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(final_seq)
    }

    pub(super) fn wait(&mut self, target_seq: u64, timeout_ns: u64) -> Result<()> {
        let bounded_ns = effective_timeout_ns(timeout_ns);
        let channel_ptr: *mut SlashP2pChannel = &raw mut *self.channel;
        // SAFETY: `channel_ptr` is initialized and exclusively owned.
        let rc = unsafe { (self.api.wait_seq)(channel_ptr, target_seq, bounded_ns) };
        if rc != 0 {
            return Err(FrtError::Vrt(format!(
                "slash_p2p_wait_seq(seq={target_seq}, timeout_ns={bounded_ns}) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    pub(super) fn read_ring(&self, src_offset: u64, dst: &mut [u8]) -> Result<()> {
        if dst.is_empty() {
            return Ok(());
        }
        let start = validate_ring_read(src_offset, dst.len(), self.channel.consumed_seq_off)?;
        // SAFETY: `[start..start + dst.len())` is within the live `ring_base` payload region.
        let src_ptr = unsafe { self.channel.ring_base.add(start) };
        // SAFETY: `src_ptr` and `dst` are non-overlapping and valid for `dst.len()` bytes.
        unsafe { ptr::copy_nonoverlapping(src_ptr, dst.as_mut_ptr(), dst.len()) };
        Ok(())
    }

    pub(super) fn status(&self) -> Result<P2pStatus> {
        // SAFETY: `self.mbox` is live and validated in `open`.
        let bar = unsafe { &*self.mbox };
        bar.sync(DMA_BUF_SYNC_START_READ)?;
        let mut raw = [0u8; 64];
        let base = bar.map.cast::<u8>();
        for (idx, chunk) in raw.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let offset = (P2P_MBOX_STAT_OFFSET as usize) + idx * 8;
            // SAFETY: `open` checked `bar.len >= P2P_MBOX_STAT_OFFSET + 64`, and `offset` is 8B-aligned.
            let word_ptr = unsafe { base.add(offset) }.cast::<u64>();
            // SAFETY: volatile 64-bit MMIO read inside bracketed BAR sync.
            let word = unsafe { ptr::read_volatile(word_ptr) };
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        bar.sync(DMA_BUF_SYNC_END_READ)?;
        decode_status(&raw)
    }

    pub(super) fn mappings(&self) -> P2pMappings {
        // SAFETY: `self.mbox` is live for `self`'s lifetime.
        let mbox_len = unsafe { (*self.mbox).len };
        P2pMappings {
            mbox_ptr: self.channel.mbox_base,
            mbox_len,
            ring_ptr: self.channel.ring_base,
            ring_len: self.channel.ring_bytes,
            slot_bytes: self.channel.slot_bytes,
        }
    }

    /// Deliberately leak native mappings if a running kernel hung on teardown.
    pub(super) fn abandon(&mut self) {
        self.mbox = ptr::null_mut();
        self.ring = ptr::null_mut();
        self.ctldev = ptr::null_mut();
        self.slave_bridge_bound = false;
    }
}

impl Drop for HwP2pMailbox {
    fn drop(&mut self) {
        if !self.mbox.is_null() {
            let mbox = std::mem::replace(&mut self.mbox, ptr::null_mut());
            // SAFETY: `mbox` was opened once via `slash_p2p_open_mbox`.
            let _ = unsafe { (self.api.bar_file_close)(mbox) };
        }
        if self.slave_bridge_bound && !self.ctldev.is_null() {
            let mut bus_addr = 0u64;
            let mut win_bytes = 0u64;
            // SAFETY: `window_bytes == 0` with `TARGET_EXTERNAL` unbinds entry 0 so the kernel
            // drops its pinned reference to the Host DMA Ring before `free_host_ring`.
            let _ = unsafe {
                (self.api.bind_slave_bridge)(
                    self.ctldev,
                    SLAVE_BRIDGE_TARGET_EXTERNAL,
                    -1,
                    SLAVE_BRIDGE_ENTRY_INDEX,
                    &raw mut bus_addr,
                    &raw mut win_bytes,
                )
            };
            self.slave_bridge_bound = false;
        }
        if !self.ring.is_null() {
            let ring = std::mem::replace(&mut self.ring, ptr::null_mut());
            // SAFETY: `ring` was allocated once via `slash_p2p_alloc_host_ring`.
            let _ = unsafe { (self.api.free_host_ring)(ring) };
        }
        if !self.ctldev.is_null() {
            let ctldev = std::mem::replace(&mut self.ctldev, ptr::null_mut());
            // SAFETY: `ctldev` was opened once via `slash_ctldev_open`.
            let _ = unsafe { (self.api.ctldev_close)(ctldev) };
        }
    }
}

/// Memory seam implemented by `SimDevice` (and in-memory unit-test mocks) for
/// driving `p2p_mbox.v` and `bram_ctrl_host` in `.sim.vbin` simulation.
pub(super) trait SimP2pIo {
    fn p2p_populate(&mut self, address: u64, data: &[u8]) -> Result<()>;
    fn p2p_fetch(&mut self, address: u64, size: usize) -> Result<Vec<u8>>;
}

/// Pure-Rust simulation `p2p_mbox` channel mirroring `slash_p2p_channel`.
#[derive(Debug)]
pub(super) struct SimP2pMailbox {
    num_slots: u32,
    slot_bytes: u32,
    next_seq: u64,
    consumed_seq_off: u64,
    completed_seq_off: u64,
    err_status_off: u64,
}

impl SimP2pMailbox {
    pub(super) fn open(io: &mut dyn SimP2pIo, config: P2pConfig) -> Result<Self> {
        let resolved = resolve_p2p_config(config, Some(P2P_SIM_RING_MAX_BYTES))?;

        let stat_bytes = io.p2p_fetch(P2P_PL_FAST_AXI_BASE + P2P_MBOX_STAT_OFFSET, 64)?;
        let status = decode_status(&stat_bytes)?;
        verify_magic(&status)?;

        let consumed_seq_off = resolved.consumed_seq_off;
        let completed_seq_off = consumed_seq_off + P2P_COMPLETED_DELTA;
        let err_status_off = consumed_seq_off + P2P_ERR_DELTA;

        // Zero the ring tail status lines before any Doorbell is issued.
        let zero_tail = [0u8; 192];
        io.p2p_populate(P2P_HOST_RING_AXI_BASE + consumed_seq_off, &zero_tail)?;

        Ok(Self {
            num_slots: resolved.num_slots,
            slot_bytes: resolved.slot_bytes,
            next_seq: 1,
            consumed_seq_off,
            completed_seq_off,
            err_status_off,
        })
    }

    pub(super) fn mappings(&self) -> P2pMappings {
        P2pMappings {
            slot_bytes: self.slot_bytes,
            ..P2pMappings::default()
        }
    }

    pub(super) fn submit(&mut self, io: &mut dyn SimP2pIo, req: P2pSubmit<'_>) -> Result<u64> {
        let (_, max_items_per_chunk) =
            validate_p2p_submit(&req, self.slot_bytes, self.consumed_seq_off)?;

        let mut remaining = req.total_items;
        let mut tx_cursor = 0usize;
        let mut dst_cursor = req.dst_offset;
        let mut last_seq = 0u64;

        while remaining > 0 {
            let chunk_items = remaining.min(max_items_per_chunk);
            let seq = self.next_seq;
            self.next_seq += 1;

            if seq > u64::from(self.num_slots) {
                let required_credit = seq - u64::from(self.num_slots);
                self.wait_for_slot_credit(io, required_credit)?;
            }

            let slot_idx = u32::try_from((seq - 1) % u64::from(self.num_slots))
                .expect("modulo num_slots fits in u32");
            let slot_byte_offset = slot_idx * self.slot_bytes;
            let send_bytes = chunk_items * req.tx_bytes_per_item;
            let recv_bytes = chunk_items * req.rx_bytes_per_item;
            let chunk_end = tx_cursor + (send_bytes as usize);

            io.p2p_populate(
                P2P_PL_FAST_AXI_BASE + u64::from(slot_byte_offset),
                &req.tx[tx_cursor..chunk_end],
            )?;

            let doorbell = P2pDoorbell {
                slot_byte_offset,
                tx_bytes: send_bytes,
                rx_bytes: recv_bytes,
                item_count: chunk_items,
                dst_byte_offset: dst_cursor,
                flag_byte_offset: self.completed_seq_off,
                flags: req.flags,
                consumed_offset: self.consumed_seq_off,
                err_flag_offset: self.err_status_off,
                seq_id: seq,
            };
            io.p2p_populate(
                P2P_PL_FAST_AXI_BASE + P2P_MBOX_DB_OFFSET,
                &doorbell.to_bytes(),
            )?;

            remaining -= chunk_items;
            tx_cursor = chunk_end;
            dst_cursor += u64::from(recv_bytes);
            last_seq = seq;
        }

        Ok(last_seq)
    }

    fn wait_for_slot_credit(&self, io: &mut dyn SimP2pIo, required_seq: u64) -> Result<()> {
        let deadline = Instant::now() + FINISH_TIMEOUT;
        loop {
            // One contiguous 136-byte fetch reads consumed_seq (+0x00),
            // completed_seq (+0x40), and err_status (+0x80) together.
            let tail = io.p2p_fetch(P2P_HOST_RING_AXI_BASE + self.consumed_seq_off, 136)?;
            let consumed = decode_u64(&tail, 0x00);
            let completed = decode_u64(&tail, 0x40);
            let err_status = decode_u64(&tail, 0x80);
            if err_status != 0 {
                return Err(FrtError::Vrt(format!(
                    "p2p_mbox reported hardware error status {err_status:#018x}"
                )));
            }
            if consumed.max(completed) >= required_seq {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(FrtError::Vrt(format!(
                    "p2p_mbox URAM slot credit wait for seq {required_seq} timed out after {}s",
                    FINISH_TIMEOUT.as_secs()
                )));
            }
            std::thread::sleep(SIM_POLL_INTERVAL);
        }
    }

    pub(super) fn wait(
        &self,
        io: &mut dyn SimP2pIo,
        target_seq: u64,
        timeout_ns: u64,
    ) -> Result<()> {
        let timeout = effective_timeout(timeout_ns);
        let deadline = Instant::now() + timeout;
        loop {
            // One 72-byte fetch reads completed_seq (+0x00) and err_status (+0x40).
            let tail = io.p2p_fetch(P2P_HOST_RING_AXI_BASE + self.completed_seq_off, 72)?;
            let completed = decode_u64(&tail, 0x00);
            let err_status = decode_u64(&tail, 0x40);
            if err_status != 0 {
                return Err(FrtError::Vrt(format!(
                    "p2p_mbox reported hardware error status {err_status:#018x} while waiting for seq {target_seq}"
                )));
            }
            if completed >= target_seq {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(FrtError::Vrt(format!(
                    "p2p_mbox wait for seq {target_seq} timed out after {} ns (completed_seq={completed})",
                    timeout.as_nanos()
                )));
            }
            std::thread::sleep(SIM_POLL_INTERVAL);
        }
    }

    pub(super) fn read_ring(
        &self,
        io: &mut dyn SimP2pIo,
        src_offset: u64,
        dst: &mut [u8],
    ) -> Result<()> {
        if dst.is_empty() {
            return Ok(());
        }
        let _ = validate_ring_read(src_offset, dst.len(), self.consumed_seq_off)?;
        let fetched = io.p2p_fetch(P2P_HOST_RING_AXI_BASE + src_offset, dst.len())?;
        dst.copy_from_slice(&fetched);
        Ok(())
    }

    pub(super) fn status(io: &mut dyn SimP2pIo) -> Result<P2pStatus> {
        let raw = io.p2p_fetch(P2P_PL_FAST_AXI_BASE + P2P_MBOX_STAT_OFFSET, 64)?;
        decode_status(&raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_candidates_use_versioned_soname_without_hardcoded_install_dirs() {
        assert_eq!(slash_candidates(None), vec!["libslash.so.1"]);
        assert_eq!(
            slash_candidates(Some(OsStr::new("/opt/slash/libslash.so.1"))),
            vec!["/opt/slash/libslash.so.1", "libslash.so.1"]
        );
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn ffi_structs_match_pinned_64_bit_slash_ctldev_layouts() {
        assert_eq!(std::mem::size_of::<SlashDeviceInfo>(), 44);
        assert_eq!(std::mem::offset_of!(SlashDeviceInfo, bdf), 4);
        assert_eq!(std::mem::offset_of!(SlashDeviceInfo, vendor_id), 36);
        assert_eq!(std::mem::offset_of!(SlashDeviceInfo, device_id), 38);
        assert_eq!(
            std::mem::offset_of!(SlashDeviceInfo, subsystem_vendor_id),
            40
        );
        assert_eq!(
            std::mem::offset_of!(SlashDeviceInfo, subsystem_device_id),
            42
        );

        assert_eq!(std::mem::size_of::<SlashHostRingFile>(), 32);
        assert_eq!(std::mem::offset_of!(SlashHostRingFile, map), 0);
        assert_eq!(std::mem::offset_of!(SlashHostRingFile, len), 8);
        assert_eq!(std::mem::offset_of!(SlashHostRingFile, dma_addr), 16);
        assert_eq!(std::mem::offset_of!(SlashHostRingFile, fd), 24);

        assert_eq!(std::mem::size_of::<SlashP2pChannel>(), 80);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, mbox_base), 0);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, ring_base), 8);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, ring_bytes), 16);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, num_slots), 24);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, slot_bytes), 28);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, next_seq), 32);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, consumed_seq_off), 40);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, completed_seq_off), 48);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, err_status_off), 56);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, doorbell_hook), 64);
        assert_eq!(std::mem::offset_of!(SlashP2pChannel, hook_ctx), 72);
    }

    #[test]
    fn sysfs_bdf_lookup_resolves_non_matching_minor_numbers() {
        let temp = tempfile::tempdir().expect("tempdir");
        let card_a = temp.path().join("slash_ctl_0000:21:00.2");
        let card_b = temp.path().join("slash_ctl_0000:a1:00.2");
        std::fs::create_dir_all(&card_a).expect("mkdir card_a");
        std::fs::create_dir_all(&card_b).expect("mkdir card_b");
        // Deliberately invert minor numbers relative to PCI bus order.
        std::fs::write(card_a.join("uevent"), "MAJOR=10\nDEVNAME=slash_ctl1\n").expect("uevent a");
        std::fs::write(card_b.join("uevent"), "MAJOR=10\nDEVNAME=slash_ctl0\n").expect("uevent b");

        assert_eq!(
            resolve_slash_ctl_in_sysfs(temp.path(), "0000:21:00").expect("resolve 21:00"),
            "/dev/slash_ctl1"
        );
        assert_eq!(
            resolve_slash_ctl_in_sysfs(temp.path(), "0000:a1:00").expect("resolve a1:00"),
            "/dev/slash_ctl0"
        );
        resolve_slash_ctl_in_sysfs(temp.path(), "0000:e1:00").expect_err("unknown BDF must fail");
    }

    #[test]
    fn shared_validator_enforces_single_frame_slot_cap_and_ring_tail_guard() {
        let tx = vec![0u8; 128 * 1024];
        // Multi-chunk submit of 128 KiB across 64 KiB slots is allowed when single_frame=false.
        validate_p2p_submit(
            &P2pSubmit {
                tx: &tx,
                total_items: 2048,
                tx_bytes_per_item: 64,
                rx_bytes_per_item: 64,
                dst_offset: 0,
                flags: 0,
                single_frame: false,
            },
            65_536,
            0x003F_F000,
        )
        .expect("chunked submit fits");

        // Same payload must fail-close when single_frame=true.
        validate_p2p_submit(
            &P2pSubmit {
                tx: &tx,
                total_items: 2048,
                tx_bytes_per_item: 64,
                rx_bytes_per_item: 64,
                dst_offset: 0,
                flags: 0,
                single_frame: true,
            },
            65_536,
            0x003F_F000,
        )
        .expect_err("single_frame exceeding slot_bytes must fail");

        // Ring reads into the 4 KiB status tail must fail-close on both HW and Sim.
        validate_ring_read(0x003F_F000 - 64, 64, 0x003F_F000).expect("last data line");
        validate_ring_read(0x003F_F000 - 64, 128, 0x003F_F000)
            .expect_err("reading into status tail must fail");
    }

    struct MockSimMbox {
        uram: Vec<u8>,
        ring: Vec<u8>,
        status_magic: u64,
        enqueued: Vec<P2pDoorbell>,
        err_on_doorbell: Option<u64>,
    }

    impl MockSimMbox {
        fn new(ring_bytes: usize, status_magic: u64) -> Self {
            Self {
                uram: vec![0u8; P2P_MBOX_URAM_BYTES as usize],
                ring: vec![0xAAu8; ring_bytes],
                status_magic,
                enqueued: Vec::new(),
                err_on_doorbell: None,
            }
        }
    }

    impl SimP2pIo for MockSimMbox {
        fn p2p_populate(&mut self, address: u64, data: &[u8]) -> Result<()> {
            if (P2P_PL_FAST_AXI_BASE..P2P_PL_FAST_AXI_BASE + u64::from(P2P_MBOX_URAM_BYTES))
                .contains(&address)
            {
                let off = usize::try_from(address - P2P_PL_FAST_AXI_BASE).expect("uram offset");
                self.uram[off..off + data.len()].copy_from_slice(data);
                return Ok(());
            }
            if address == P2P_PL_FAST_AXI_BASE + P2P_MBOX_DB_OFFSET {
                assert_eq!(data.len(), 64, "doorbell write must be 64 bytes");
                let db = P2pDoorbell {
                    slot_byte_offset: decode_u32(data, 0x00),
                    tx_bytes: decode_u32(data, 0x04),
                    rx_bytes: decode_u32(data, 0x08),
                    item_count: decode_u32(data, 0x0C),
                    dst_byte_offset: decode_u64(data, 0x10),
                    flag_byte_offset: decode_u64(data, 0x18),
                    flags: decode_u64(data, 0x20),
                    consumed_offset: decode_u64(data, 0x28),
                    err_flag_offset: decode_u64(data, 0x30),
                    seq_id: decode_u64(data, 0x38),
                };
                if let Some(err_code) = self.err_on_doorbell {
                    let err_off = usize::try_from(db.err_flag_offset).expect("err offset");
                    self.ring[err_off..err_off + 8].copy_from_slice(&err_code.to_le_bytes());
                } else {
                    // Simulate echo transform: invert every byte from URAM slot into Host Ring.
                    let src_off = db.slot_byte_offset as usize;
                    let dst_off = usize::try_from(db.dst_byte_offset).expect("dst offset");
                    let rx_len = db.rx_bytes as usize;
                    for i in 0..rx_len {
                        let b = self.uram[src_off + (i % (db.tx_bytes as usize))];
                        self.ring[dst_off + i] = !b;
                    }
                    let flag_off = usize::try_from(db.flag_byte_offset).expect("flag offset");
                    self.ring[flag_off..flag_off + 8].copy_from_slice(&db.seq_id.to_le_bytes());
                }
                self.enqueued.push(db);
                return Ok(());
            }
            if address >= P2P_HOST_RING_AXI_BASE {
                let off = usize::try_from(address - P2P_HOST_RING_AXI_BASE).expect("ring offset");
                self.ring[off..off + data.len()].copy_from_slice(data);
                return Ok(());
            }
            Err(FrtError::Vrt(format!(
                "unmapped populate address {address:#x}"
            )))
        }

        fn p2p_fetch(&mut self, address: u64, size: usize) -> Result<Vec<u8>> {
            if address == P2P_PL_FAST_AXI_BASE + P2P_MBOX_STAT_OFFSET {
                assert_eq!(size, 64, "status read must be 64 bytes");
                let mut raw = vec![0u8; 64];
                let last_seq = self.enqueued.last().map_or(0, |db| db.seq_id);
                raw[0x00..0x08].copy_from_slice(&self.status_magic.to_le_bytes());
                raw[0x08..0x10].copy_from_slice(&last_seq.to_le_bytes());
                raw[0x10..0x18].copy_from_slice(&last_seq.to_le_bytes());
                raw[0x18..0x20].copy_from_slice(&last_seq.to_le_bytes());
                raw[0x30..0x38].copy_from_slice(&42u64.to_le_bytes());
                return Ok(raw);
            }
            if address >= P2P_HOST_RING_AXI_BASE {
                let off = usize::try_from(address - P2P_HOST_RING_AXI_BASE).expect("ring offset");
                return Ok(self.ring[off..off + size].to_vec());
            }
            Err(FrtError::Vrt(format!(
                "unmapped fetch address {address:#x}"
            )))
        }
    }

    #[test]
    fn sim_p2p_mailbox_verifies_magic_and_chunks_oversized_batches_across_slots() {
        let mut bad_hw = MockSimMbox::new(P2P_RING_DEFAULT_BYTES, 0);
        let bad_err = SimP2pMailbox::open(&mut bad_hw, P2pConfig::default()).unwrap_err();
        assert!(
            bad_err.to_string().contains("SLASH_M1"),
            "missing p2p_mbox magic must be diagnosed: {bad_err}"
        );

        let mut hw = MockSimMbox::new(P2P_RING_DEFAULT_BYTES, P2P_MBOX_MAGIC_V1);
        let mut mbox = SimP2pMailbox::open(
            &mut hw,
            P2pConfig {
                ring_bytes: 0,
                num_slots: 4,
            },
        )
        .expect("open valid p2p_mbox");
        assert_eq!(mbox.mappings().slot_bytes, 65_536);

        // 2500 items x 64B = 160000B (> 64 KiB slot, splits into 1024 + 1024 + 452 across 3 slots).
        let tx: Vec<u8> = (0..(2500 * 64))
            .map(|i| u8::try_from(i & 0xFF).expect("byte"))
            .collect();
        let seq = mbox
            .submit(
                &mut hw,
                P2pSubmit {
                    tx: &tx,
                    total_items: 2500,
                    tx_bytes_per_item: 64,
                    rx_bytes_per_item: 64,
                    dst_offset: 0x100,
                    flags: 0,
                    single_frame: false,
                },
            )
            .expect("chunked submit");
        assert_eq!(seq, 3, "2500 x 64B splits into 3 64KiB-bounded chunks");
        assert_eq!(hw.enqueued.len(), 3, "3 doorbells issued");
        assert_eq!(hw.enqueued[0].slot_byte_offset, 0, "chunk 1 uses slot 0");
        assert_eq!(
            hw.enqueued[1].slot_byte_offset, 0x1_0000,
            "chunk 2 uses slot 1"
        );
        assert_eq!(
            hw.enqueued[2].slot_byte_offset, 0x2_0000,
            "chunk 3 uses slot 2"
        );
        assert_eq!(hw.enqueued[2].item_count, 452, "tail chunk item count");
        assert_eq!(
            hw.enqueued[2].dst_byte_offset,
            0x100 + 2048 * 64,
            "tail chunk destination offset advances by prior RX bytes"
        );

        mbox.wait(&mut hw, seq, 1_000_000_000).expect("wait seq 3");
        let mut rx = vec![0u8; tx.len()];
        mbox.read_ring(&mut hw, 0x100, &mut rx).expect("read ring");
        for (idx, (&sent, &got)) in tx.iter().zip(&rx).enumerate() {
            assert_eq!(got, !sent, "byte mismatch at {idx}");
        }

        let status = SimP2pMailbox::status(&mut hw).expect("read status");
        assert_eq!(status.last_completed_seq, 3, "completed seq matches");
        assert_eq!(status.last_e2e_cycles, 42, "telemetry cycles decoded");
    }

    #[test]
    fn sim_p2p_mailbox_surfaces_hardware_error_flag() {
        let mut hw = MockSimMbox::new(P2P_RING_DEFAULT_BYTES, P2P_MBOX_MAGIC_V1);
        let mut mbox = SimP2pMailbox::open(
            &mut hw,
            P2pConfig {
                ring_bytes: 0,
                num_slots: 4,
            },
        )
        .expect("open");
        hw.err_on_doorbell = Some(0xDEAD_BEEF_0000_0001);
        let tx = vec![0u8; 64];
        let seq = mbox
            .submit(
                &mut hw,
                P2pSubmit {
                    tx: &tx,
                    total_items: 1,
                    tx_bytes_per_item: 64,
                    rx_bytes_per_item: 64,
                    dst_offset: 0,
                    flags: 0,
                    single_frame: true,
                },
            )
            .expect("submit");
        let err = mbox.wait(&mut hw, seq, 10_000_000).unwrap_err();
        assert!(
            err.to_string().contains("0xdeadbeef00000001"),
            "error status must surface: {err}"
        );
    }
}

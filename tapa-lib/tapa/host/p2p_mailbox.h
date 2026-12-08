#pragma once

#include <cstddef>
#include <cstdint>
#include <string>
#include <tuple>
#include <type_traits>
#include <utility>

#include "tapa/host/frt/c_api.h"
#include "tapa/host/frt/instance.h"
#include "tapa/host/stream.h"
#include "tapa/host/task.h"

namespace tapa {

/// Configuration options for opening a SLASH Compute Shell `p2p_mbox` session.
struct p2p_options {
  static constexpr size_t kDefaultRingBytes = 4ULL << 20;
  static constexpr uint32_t kDefaultNumSlots = 4;

  /// Host DMA Ring allocation size in bytes (0 also selects kDefaultRingBytes).
  size_t ring_bytes = kDefaultRingBytes;
  /// Number of URAM pipeline slots across the 256 KiB mailbox (1, 2, or 4).
  uint32_t num_slots = kDefaultNumSlots;
};

/// 64-byte read-only telemetry snapshot at `p2p_mbox + 0x40040`.
using p2p_status = P2pStatus;

/// Doorbell `flags` bitmask constants (`slash_p2p_doorbell::flags`).
inline constexpr uint64_t p2p_db_flag_emit_header = 1ULL << 0;
inline constexpr uint64_t p2p_db_flag_write_consumed_seq = 1ULL << 1;
inline constexpr uint64_t p2p_db_flag_loopback_bypass = 1ULL << 2;
inline constexpr uint64_t p2p_db_flag_clear_err = 1ULL << 3;

/// Placeholder tag passed in place of top-level `tapa::istream` /
/// `tapa::ostream` parameters when opening a hybrid `p2p_mailbox` session.
struct p2p_stream_tag {};
inline constexpr p2p_stream_tag p2p{};

namespace internal {

template <typename Param>
struct is_p2p_stream_param : std::false_type {};
template <typename T>
struct is_p2p_stream_param<istream<T>> : std::true_type {};
template <typename T>
struct is_p2p_stream_param<ostream<T>> : std::true_type {};

template <typename Param, typename Instance, typename Arg>
void bind_p2p_top_arg(Instance& instance, int& idx, int& bound_non_stream,
                      Arg&& arg) {
  using BareParam = std::decay_t<Param>;
  using BareArg = std::decay_t<Arg>;
  if constexpr (is_p2p_stream_param<BareParam>::value) {
    static_assert(std::is_same_v<BareArg, p2p_stream_tag>,
                  "pass `tapa::p2p` for top-level p2p_mbox stream parameters");
    // `slashkit` omits `axis` stream ports from `system_map.xml`
    // `<functional_args>` and numbers `idx` densely across `s_axi_control`
    // arguments only.
    (void)idx;
  } else {
    accessor<Param, Arg>::access(instance, idx, std::forward<Arg>(arg));
    ++bound_non_stream;
  }
}

template <typename Func, typename Instance, size_t... Is, typename... Args>
int bind_p2p_top_args(Instance& instance, std::index_sequence<Is...>,
                      Args&&... args) {
  using FuncType = std::decay_t<Func>;
  using Params = typename function_traits<FuncType>::params;
  static_assert(sizeof...(Args) == std::tuple_size_v<Params>,
                "argument count does not match top task signature");
  int idx = 0;
  int bound_non_stream = 0;
  (bind_p2p_top_arg<std::tuple_element_t<Is, Params>>(
       instance, idx, bound_non_stream, std::forward<Args>(args)),
   ...);
  return bound_non_stream;
}

}  // namespace internal

/// Persistent SLASH Compute Shell `p2p_mbox` session owning the underlying
/// device/simulator instance (keeping any HBM/DDR buffers and `vpp_sim`
/// alive across zero-BAR0 P2P batches).
///
/// Framing & ring management contract:
/// - `p2p_mbox_0` hardware asserts `axis_out_tlast` once at the end of each
///   Doorbell command (`<= slot_bytes()`) and ignores `axis_in_tlast` (sizing
///   responses strictly from `total_items * rx_bytes_per_item`).
/// - Use `submit_frame` / `transact_frame` when `tapa::axis<T>::last` marks an
///   atomic message boundary: batches exceeding `slot_bytes()` fail immediately
///   instead of splitting into multiple `TLAST`-terminated chunks.
/// - Use `submit` / `transact` for multi-slot throughput when per-chunk `TLAST`
///   is acceptable (or with raw 512-bit streams that ignore `TLAST`).
/// - Callers issuing multiple in-flight `submit` calls before `wait` are
///   responsible for partitioning non-overlapping `dst_offset` ranges within
///   the Host DMA Ring payload region.
class p2p_mailbox {
 public:
  p2p_mailbox(p2p_mailbox&& other) noexcept
      : instance_(std::move(other.instance_)),
        mbox_ptr_(std::exchange(other.mbox_ptr_, nullptr)),
        mbox_len_(std::exchange(other.mbox_len_, 0)),
        ring_ptr_(std::exchange(other.ring_ptr_, nullptr)),
        ring_len_(std::exchange(other.ring_len_, 0)),
        slot_bytes_(std::exchange(other.slot_bytes_, 0)) {}

  p2p_mailbox& operator=(p2p_mailbox&& other) noexcept {
    if (this != &other) {
      instance_ = std::move(other.instance_);
      mbox_ptr_ = std::exchange(other.mbox_ptr_, nullptr);
      mbox_len_ = std::exchange(other.mbox_len_, 0);
      ring_ptr_ = std::exchange(other.ring_ptr_, nullptr);
      ring_len_ = std::exchange(other.ring_len_, 0);
      slot_bytes_ = std::exchange(other.slot_bytes_, 0);
    }
    return *this;
  }
  p2p_mailbox(const p2p_mailbox&) = delete;
  p2p_mailbox& operator=(const p2p_mailbox&) = delete;
  ~p2p_mailbox() = default;

  /// Open a pure-stream (`ap_ctrl_none`) `p2p_mbox` VBIN or `.sim.vbin`.
  static p2p_mailbox open(const std::string& bitstream,
                          p2p_options options = {}) {
    internal::frt::Instance instance(bitstream);
    instance.P2pOpen(options.ring_bytes, options.num_slots);
    return p2p_mailbox(std::move(instance));
  }

  /// Open a hybrid (`ap_ctrl_hs` + `tapa::detach`) or pure-stream VBIN with
  /// default `p2p_options`.
  template <
      typename Func, typename... Args,
      typename = std::enable_if_t<
          internal::is_callable_v<std::remove_reference_t<Func>>>>
  static p2p_mailbox open(Func&& f, const std::string& bitstream,
                          Args&&... args) {
    return open(p2p_options{}, std::forward<Func>(f), bitstream,
                std::forward<Args>(args)...);
  }

  /// Open a hybrid (`ap_ctrl_hs` + `tapa::detach`) or pure-stream VBIN with
  /// explicit `p2p_options`, uploading HBM/DDR buffers and pulsing `ap_start`
  /// once when the top task has scalar or `mmap` parameters.
  template <
      typename Func, typename... Args,
      typename = std::enable_if_t<
          internal::is_callable_v<std::remove_reference_t<Func>>>>
  static p2p_mailbox open(p2p_options options, Func&&,
                          const std::string& bitstream, Args&&... args) {
    internal::frt::Instance instance(bitstream);
    const int non_stream = internal::bind_p2p_top_args<Func>(
        instance, std::index_sequence_for<Args...>{},
        std::forward<Args>(args)...);
    if (non_stream > 0) {
      instance.WriteToDevice();
      instance.Exec();
      instance.Finish();
    }
    instance.P2pOpen(options.ring_bytes, options.num_slots);
    return p2p_mailbox(std::move(instance));
  }

  /// Submit `total_items` across URAM slots (splitting batches larger than
  /// `slot_bytes()` into slot-sized Doorbell chunks, each ending with
  /// `axis_out_tlast`) and return the final sequence ID.
  uint64_t submit(const void* tx_buf, uint32_t total_items,
                  uint32_t tx_bytes_per_item, uint32_t rx_bytes_per_item,
                  uint64_t dst_offset = 0, uint64_t flags = 0) {
    return instance_.P2pSubmit(tx_buf, total_items, tx_bytes_per_item,
                               rx_bytes_per_item, dst_offset, flags,
                               /*single_frame=*/false);
  }

  /// Submit an atomic single-Doorbell frame (`total_items * tx_bytes_per_item
  /// <= slot_bytes()`), guaranteeing exactly one `axis_out_tlast` at the final
  /// beat.
  uint64_t submit_frame(const void* tx_buf, uint32_t total_items,
                        uint32_t tx_bytes_per_item, uint32_t rx_bytes_per_item,
                        uint64_t dst_offset = 0, uint64_t flags = 0) {
    return instance_.P2pSubmit(tx_buf, total_items, tx_bytes_per_item,
                               rx_bytes_per_item, dst_offset, flags,
                               /*single_frame=*/true);
  }

  /// Poll `completed_seq` until `>= target_seq` (`timeout_ns == 0` uses the
  /// default 60 s bounded timeout).
  void wait(uint64_t target_seq, uint64_t timeout_ns = 0) {
    instance_.P2pWait(target_seq, timeout_ns);
  }

  /// Copy `bytes` from the Host DMA Ring data region at `src_offset` into
  /// `dst_buf`.
  void read_ring(uint64_t src_offset, void* dst_buf, size_t bytes) {
    instance_.P2pReadRing(src_offset, dst_buf, bytes);
  }

  /// Synchronous round-trip helper: `submit` -> `wait` -> `read_ring`.
  void transact(const void* tx_buf, uint32_t total_items,
                uint32_t tx_bytes_per_item, uint32_t rx_bytes_per_item,
                void* rx_buf, uint64_t dst_offset = 0, uint64_t flags = 0,
                uint64_t timeout_ns = 0) {
    const uint64_t seq = submit(tx_buf, total_items, tx_bytes_per_item,
                                rx_bytes_per_item, dst_offset, flags);
    finish_transact(seq, total_items, rx_bytes_per_item, rx_buf, dst_offset,
                    timeout_ns);
  }

  /// Synchronous single-frame round-trip helper: `submit_frame` -> `wait` ->
  /// `read_ring` (guarantees a single Doorbell and single `axis_out_tlast`).
  void transact_frame(const void* tx_buf, uint32_t total_items,
                      uint32_t tx_bytes_per_item, uint32_t rx_bytes_per_item,
                      void* rx_buf, uint64_t dst_offset = 0, uint64_t flags = 0,
                      uint64_t timeout_ns = 0) {
    const uint64_t seq = submit_frame(tx_buf, total_items, tx_bytes_per_item,
                                      rx_bytes_per_item, dst_offset, flags);
    finish_transact(seq, total_items, rx_bytes_per_item, rx_buf, dst_offset,
                    timeout_ns);
  }

  /// Read the 64-byte hardware diagnostic snapshot at `p2p_mbox + 0x40040`.
  p2p_status status() { return instance_.P2pGetStatus(); }

  /// Capacity in bytes of one URAM slot (`256 KiB / num_slots`, e.g. 64 KiB
  /// when `num_slots == 4`).
  size_t slot_bytes() const noexcept { return slot_bytes_; }

  /// Direct userspace pointer to the 260 KiB WC-mapped PF3 BAR4 `p2p_mbox`
  /// window on hardware (`nullptr` on `.sim.vbin`).
  uint8_t* mbox_data() const noexcept { return mbox_ptr_; }
  size_t mbox_size() const noexcept { return mbox_len_; }

  /// Direct userspace pointer to the contiguous Host DMA Ring on hardware
  /// (`nullptr` on `.sim.vbin`), suitable for CUDA/HIP host registration.
  uint8_t* ring_data() const noexcept { return ring_ptr_; }
  size_t ring_size() const noexcept { return ring_len_; }

 private:
  explicit p2p_mailbox(internal::frt::Instance&& instance)
      : instance_(std::move(instance)) {
    uint32_t sb = 0;
    instance_.P2pGetMappings(&mbox_ptr_, &mbox_len_, &ring_ptr_, &ring_len_,
                             &sb);
    slot_bytes_ = static_cast<size_t>(sb);
  }

  void finish_transact(uint64_t seq, uint32_t total_items,
                       uint32_t rx_bytes_per_item, void* rx_buf,
                       uint64_t dst_offset, uint64_t timeout_ns) {
    wait(seq, timeout_ns);
    const size_t rx_total =
        static_cast<size_t>(total_items) * static_cast<size_t>(rx_bytes_per_item);
    if (rx_buf != nullptr && rx_total > 0) {
      read_ring(dst_offset, rx_buf, rx_total);
    }
  }

  internal::frt::Instance instance_;
  uint8_t* mbox_ptr_ = nullptr;
  size_t mbox_len_ = 0;
  uint8_t* ring_ptr_ = nullptr;
  size_t ring_len_ = 0;
  size_t slot_bytes_ = 0;
};

}  // namespace tapa

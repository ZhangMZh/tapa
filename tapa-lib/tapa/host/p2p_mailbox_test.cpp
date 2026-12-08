#include <tapa.h>

#include <cstdint>
#include <cstring>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

namespace tapa {
namespace {

struct ArgRecorder {
  struct Buffer {
    int index;
    const void* ptr;
    size_t bytes;
    BufferAccess access;
  };
  struct Scalar {
    int index;
    uint64_t value;
    size_t size;
  };

  std::vector<Buffer> buffers;
  std::vector<Scalar> scalars;
  int stream_calls = 0;

  void SetBufferArg(int index, const void* ptr, size_t bytes,
                    BufferAccess access) {
    buffers.push_back({index, ptr, bytes, access});
  }

  void SetScalarArg(int index, const void* data, size_t size) {
    uint64_t val = 0;
    std::memcpy(&val, data, size);
    scalars.push_back({index, val, size});
  }

  void SetStreamArg(int, const std::string&) { ++stream_calls; }
};

void PureStreamTop(tapa::istream<tapa::axis<tapa::u<512>>>&,
                   tapa::ostream<tapa::axis<tapa::u<512>>>&) {}

void HybridTop(tapa::istream<tapa::u<512>>&, tapa::mmaps<uint64_t, 2>,
               tapa::ostream<tapa::u<512>>&, uint32_t) {}

TEST(P2pMailboxTest, PureStreamTopSkipsStreamBindingsAndNeedsNoBar0Start) {
  ArgRecorder recorder;
  const int bound = internal::bind_p2p_top_args<decltype(PureStreamTop)>(
      recorder, std::make_index_sequence<2>{}, tapa::p2p, tapa::p2p);
  EXPECT_EQ(bound, 0);
  EXPECT_EQ(recorder.stream_calls, 0);
  EXPECT_TRUE(recorder.buffers.empty());
  EXPECT_TRUE(recorder.scalars.empty());
}

TEST(P2pMailboxTest, HybridTopPacksFunctionalArgIndicesSkippingStreams) {
  ArgRecorder recorder;
  std::vector<uint64_t> w0(8, 11);
  std::vector<uint64_t> w1(8, 22);
  std::vector<std::vector<uint64_t>> weights = {w0, w1};

  // `slashkit` emits `system_map.xml` `<functional_args>` only for
  // `s_axi_control`-backed arguments, numbered densely:
  //   req (istream -> omitted)
  //   weights_0 -> idx 0
  //   weights_1 -> idx 1
  //   resp (ostream -> omitted)
  //   scale -> idx 2
  const int bound = internal::bind_p2p_top_args<decltype(HybridTop)>(
      recorder, std::make_index_sequence<4>{}, tapa::p2p,
      tapa::read_only_mmaps<uint64_t, 2>(weights), tapa::p2p, 77u);

  EXPECT_EQ(bound, 2);
  EXPECT_EQ(recorder.stream_calls, 0);
  ASSERT_EQ(recorder.buffers.size(), 2u);
  EXPECT_EQ(recorder.buffers[0].index, 0);
  EXPECT_EQ(recorder.buffers[0].access, BufferAccess::ReadOnly);
  EXPECT_EQ(recorder.buffers[1].index, 1);
  EXPECT_EQ(recorder.buffers[1].access, BufferAccess::ReadOnly);
  ASSERT_EQ(recorder.scalars.size(), 1u);
  EXPECT_EQ(recorder.scalars[0].index, 2);
  EXPECT_EQ(recorder.scalars[0].value, 77u);
  EXPECT_EQ(recorder.scalars[0].size, sizeof(uint32_t));
}

TEST(P2pMailboxTest, SubmitAndOpenSignaturesResolveUnambiguously) {
  EXPECT_EQ(p2p_options{}.ring_bytes, p2p_options::kDefaultRingBytes);
  EXPECT_EQ(p2p_options{}.num_slots, p2p_options::kDefaultNumSlots);

  std::vector<uint64_t> vec(8, 0);
  uint64_t dst = 4096;

  static_assert(
      std::is_same_v<decltype(std::declval<p2p_mailbox&>().slot_bytes()),
                     size_t>);
  static_assert(
      std::is_same_v<decltype(std::declval<p2p_mailbox&>().submit(
                         vec.data(), 1, 64, 64, 0)),
                     uint64_t>);
  static_assert(
      std::is_same_v<decltype(std::declval<p2p_mailbox&>().submit(
                         vec.data(), vec.size(), 64, 64, dst)),
                     uint64_t>);
  static_assert(
      std::is_same_v<decltype(std::declval<p2p_mailbox&>().submit_frame(
                         vec.data(), 1, 64, 64, 0)),
                     uint64_t>);
  static_assert(
      std::is_same_v<decltype(std::declval<p2p_mailbox&>().submit_frame(
                         vec.data(), vec.size(), 64, 64, dst)),
                     uint64_t>);
  static_assert(
      std::is_same_v<decltype(p2p_mailbox::open("missing.vbin")), p2p_mailbox>);
  static_assert(
      std::is_same_v<decltype(p2p_mailbox::open("missing.vbin", p2p_options{})),
                     p2p_mailbox>);
  static_assert(
      std::is_same_v<decltype(p2p_mailbox::open(PureStreamTop, "missing.vbin",
                                                tapa::p2p, tapa::p2p)),
                     p2p_mailbox>);
  static_assert(
      std::is_same_v<decltype(p2p_mailbox::open(p2p_options{}, PureStreamTop,
                                                "missing.vbin", tapa::p2p,
                                                tapa::p2p)),
                     p2p_mailbox>);
}

}  // namespace
}  // namespace tapa

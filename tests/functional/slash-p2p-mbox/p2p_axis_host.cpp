#include "p2p_axis.h"

#include <array>
#include <cstdint>
#include <cstring>
#include <iostream>
#include <vector>

#include <gflags/gflags.h>

DEFINE_string(bitstream, "", "path to .vbin or .sim.vbin; empty runs csim");

namespace {

using BeatWords = std::array<uint64_t, 8>;

constexpr uint64_t kSlashMboxMagicVersion = 0x534C4153485F4D31ULL;
constexpr uint64_t kWaitTimeoutNs = 30'000'000'000ULL;

BeatWords MakeInputBeat(uint64_t seed) {
  BeatWords w{};
  for (size_t lane = 0; lane < 8; ++lane) {
    w[lane] = (seed << 8) ^ (0x1111111111111111ULL * (lane + 1));
  }
  return w;
}

BeatWords ExpectedBeat(const BeatWords& in, uint64_t beat_in_frame) {
  BeatWords out{};
  for (size_t lane = 0; lane < 8; ++lane) {
    out[lane] = (in[lane] ^ kAxisXorMask) + beat_in_frame;
  }
  return out;
}

tapa::u<512> WordsToU512(const BeatWords& w) {
  tapa::u<512> v = 0;
  for (int lane = 0; lane < 8; ++lane) {
    v(64 * lane + 63, 64 * lane) = w[lane];
  }
  return v;
}

BeatWords U512ToWords(const tapa::u<512>& v) {
  BeatWords w{};
  for (int lane = 0; lane < 8; ++lane) {
    w[lane] = static_cast<uint64_t>(v(64 * lane + 63, 64 * lane));
  }
  return w;
}

int RunSoftwareSim() {
  tapa::stream<AxisBeat, 8> req_q("req");
  tapa::stream<AxisBeat, 8> resp_q("resp");
  int errors = 0;

  tapa::task()
      .invoke(P2pAxisEcho, req_q, resp_q)
      .invoke(
          [&](tapa::ostream<AxisBeat>& req, tapa::istream<AxisBeat>& resp) {
            uint64_t seed = 1;
            for (int frame_len : {3, 2, 4}) {
              for (int b = 0; b < frame_len; ++b) {
                AxisBeat pkt;
                const auto in_words = MakeInputBeat(seed + b);
                pkt.data = WordsToU512(in_words);
                pkt.keep = ~tapa::u<64>(0);
                pkt.strb = ~tapa::u<64>(0);
                pkt.last = (b + 1 == frame_len) ? 1 : 0;
                req.write(pkt);
              }
              for (int b = 0; b < frame_len; ++b) {
                const AxisBeat got = resp.read();
                const auto exp = ExpectedBeat(MakeInputBeat(seed + b), b);
                if (U512ToWords(got.data) != exp ||
                    got.last != ((b + 1 == frame_len) ? 1 : 0)) {
                  ++errors;
                }
              }
              seed += 100;
            }
          },
          req_q, resp_q);
  return errors;
}

int RunP2pMailbox(const std::string& bitstream) {
  auto mbox = tapa::p2p_mailbox::open(bitstream);
  if (mbox.slot_bytes() != 65536u) {
    std::cerr << "unexpected slot_bytes: " << mbox.slot_bytes() << std::endl;
    return 1;
  }
  const auto init_stat = mbox.status();
  if (init_stat.magic_version != kSlashMboxMagicVersion) {
    std::cerr << "unexpected magic_version: " << std::hex
              << init_stat.magic_version << std::endl;
    return 1;
  }

  int errors = 0;
  uint64_t seed = 10;
  // Two explicit variable-length single-Doorbell frames (3 beats, then 4 beats)
  // verifying that `transact_frame` emits exactly one `axis_out_tlast` per call
  // and resets `beat_in_frame` at the end of each frame.
  for (uint32_t beats : {3u, 4u}) {
    std::vector<BeatWords> tx(beats);
    std::vector<BeatWords> rx(beats);
    for (uint32_t b = 0; b < beats; ++b) {
      tx[b] = MakeInputBeat(seed + b);
    }
    mbox.transact_frame(tx.data(), beats, 64, 64, rx.data(), /*dst_offset=*/0,
                        /*flags=*/0, kWaitTimeoutNs);
    for (uint32_t b = 0; b < beats; ++b) {
      if (rx[b] != ExpectedBeat(tx[b], b)) {
        std::cerr << "frame(" << beats << ") mismatch at beat " << b
                  << std::endl;
        ++errors;
      }
    }
    seed += 100;
  }

  // Oversized 1200-beat batch (76,800B > 64 KiB URAM slot -> 1024 + 176 beats
  // across slots 0 and 1, with TLAST at beat 1023 and beat 175).
  constexpr uint32_t kLargeBeats = 1200;
  std::vector<BeatWords> tx_large(kLargeBeats);
  std::vector<BeatWords> rx_large(kLargeBeats);
  for (uint32_t b = 0; b < kLargeBeats; ++b) {
    tx_large[b] = MakeInputBeat(1000 + b);
  }
  mbox.transact(tx_large.data(), kLargeBeats, 64, 64, rx_large.data(),
                /*dst_offset=*/0x1000, /*flags=*/0, kWaitTimeoutNs);
  for (uint32_t b = 0; b < kLargeBeats; ++b) {
    const uint64_t local_beat = (b < 1024) ? b : (b - 1024);
    if (rx_large[b] != ExpectedBeat(tx_large[b], local_beat)) {
      if (errors < 8) {
        std::cerr << "large batch mismatch at beat " << b << std::endl;
      }
      ++errors;
    }
  }

  const auto end_stat = mbox.status();
  if (end_stat.last_completed_seq != 4 || end_stat.err_param_cnt != 0 ||
      end_stat.err_overflow_cnt != 0) {
    std::cerr << "unexpected final status: completed="
              << end_stat.last_completed_seq
              << " err_param=" << end_stat.err_param_cnt
              << " err_overflow=" << end_stat.err_overflow_cnt << std::endl;
    ++errors;
  }
  return errors;
}

}  // namespace

int main(int argc, char* argv[]) {
  gflags::ParseCommandLineFlags(&argc, &argv, /*remove_flags=*/true);
  const int errors = FLAGS_bitstream.empty() ? RunSoftwareSim()
                                             : RunP2pMailbox(FLAGS_bitstream);
  if (errors == 0) {
    std::clog << "PASS!" << std::endl;
    return 0;
  }
  std::cerr << "FAIL (" << errors << " errors)" << std::endl;
  return 1;
}

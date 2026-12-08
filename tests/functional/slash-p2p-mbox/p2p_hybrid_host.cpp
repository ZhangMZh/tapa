#include "p2p_hybrid.h"

#include <array>
#include <cstdint>
#include <iostream>
#include <vector>

#include <gflags/gflags.h>

DEFINE_string(bitstream, "", "path to .vbin or .sim.vbin; empty runs csim");

namespace {

using BeatWords = std::array<uint64_t, 8>;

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

BeatWords MakeBeat(uint64_t base) {
  BeatWords w{};
  for (size_t lane = 0; lane < 8; ++lane) {
    w[lane] = base * 17ULL + lane * 3ULL;
  }
  return w;
}

BeatWords ExpectedHybrid(const BeatWords& x, const BeatWords& w,
                         uint32_t bias) {
  BeatWords out{};
  for (size_t lane = 0; lane < 8; ++lane) {
    out[lane] = (x[lane] + w[lane] + static_cast<uint64_t>(bias)) ^
                (kHybridLaneXorStep * lane);
  }
  return out;
}

int RunSoftwareSim(const std::vector<BeatWords>& weight_words, uint32_t bias) {
  std::vector<tapa::u<512>> weights(weight_words.size());
  for (size_t i = 0; i < weight_words.size(); ++i) {
    weights[i] = WordsToU512(weight_words[i]);
  }
  tapa::stream<tapa::u<512>, 8> req_q("req");
  tapa::stream<tapa::u<512>, 8> resp_q("resp");
  int errors = 0;

  tapa::task()
      .invoke(P2pHybridLinear,
              tapa::read_only_mmap<const tapa::u<512>>(weights), req_q, resp_q,
              bias)
      .invoke(
          [&](tapa::ostream<tapa::u<512>>& req,
              tapa::istream<tapa::u<512>>& resp) {
            uint32_t global_idx = 0;
            for (int batch_len : {5, 7}) {
              for (int b = 0; b < batch_len; ++b) {
                req.write(WordsToU512(MakeBeat(global_idx + b)));
              }
              for (int b = 0; b < batch_len; ++b) {
                const auto got = U512ToWords(resp.read());
                const auto exp = ExpectedHybrid(
                    MakeBeat(global_idx + b),
                    weight_words[(global_idx + b) & (kHybridWeightCount - 1u)],
                    bias);
                if (got != exp) {
                  ++errors;
                }
              }
              global_idx += batch_len;
            }
          },
          req_q, resp_q);
  return errors;
}

int RunP2pMailbox(const std::string& bitstream,
                  const std::vector<BeatWords>& weight_words, uint32_t bias) {
  std::vector<tapa::u<512>> weights(weight_words.size());
  for (size_t i = 0; i < weight_words.size(); ++i) {
    weights[i] = WordsToU512(weight_words[i]);
  }

  // One-time HBM0 upload + ap_start handshake; HBM buffer and vpp_sim stay
  // alive inside `mbox` across all subsequent zero-BAR0 P2P batches.
  auto mbox = tapa::p2p_mailbox::open(
      P2pHybridLinear, bitstream,
      tapa::read_only_mmap<const tapa::u<512>>(weights), tapa::p2p, tapa::p2p,
      bias);

  int errors = 0;
  uint32_t global_idx = 0;
  for (uint32_t batch_beats : {3u, 5u, 9u, 16u}) {
    std::vector<BeatWords> tx(batch_beats);
    std::vector<BeatWords> rx(batch_beats);
    for (uint32_t b = 0; b < batch_beats; ++b) {
      tx[b] = MakeBeat(global_idx + b);
    }
    const uint64_t dst_off = static_cast<uint64_t>(global_idx) * 64ULL;
    const uint64_t seq = mbox.submit(tx.data(), tx.size(), 64, 64, dst_off);
    mbox.wait(seq, 10000000000ULL);
    mbox.read_ring(dst_off, rx.data(), batch_beats * 64u);
    for (uint32_t b = 0; b < batch_beats; ++b) {
      const auto exp = ExpectedHybrid(
          tx[b], weight_words[(global_idx + b) & (kHybridWeightCount - 1u)],
          bias);
      if (rx[b] != exp) {
        std::cerr << "hybrid batch(" << batch_beats << ") mismatch at beat "
                  << b << std::endl;
        ++errors;
      }
    }
    global_idx += batch_beats;
  }
  return errors;
}

}  // namespace

int main(int argc, char* argv[]) {
  gflags::ParseCommandLineFlags(&argc, &argv, /*remove_flags=*/true);
  const std::vector<BeatWords> weight_words = {
      MakeBeat(100), MakeBeat(200), MakeBeat(300), MakeBeat(400)};
  constexpr uint32_t kBias = 42;
  const int errors =
      FLAGS_bitstream.empty()
          ? RunSoftwareSim(weight_words, kBias)
          : RunP2pMailbox(FLAGS_bitstream, weight_words, kBias);
  if (errors == 0) {
    std::clog << "PASS!" << std::endl;
    return 0;
  }
  std::cerr << "FAIL (" << errors << " errors)" << std::endl;
  return 1;
}

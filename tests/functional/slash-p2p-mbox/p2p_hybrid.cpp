#include "p2p_hybrid.h"

void LoadAndAddWeights(tapa::mmap<const tapa::u<512>> weights,
                       tapa::istream<tapa::u<512>>& req,
                       tapa::ostream<tapa::u<512>>& stage_q, uint32_t bias) {
  tapa::u<512> local_w[kHybridWeightCount];
  [[tapa::pipeline(1)]] for (uint32_t i = 0; i < kHybridWeightCount; ++i) {
    local_w[i] = weights[i];
  }
  uint32_t idx = 0;
  [[tapa::pipeline(1)]] for (;;) {
    tapa::u<512> x;
    if (req.try_read(x)) {
      const tapa::u<512> w = local_w[idx & (kHybridWeightCount - 1u)];
      tapa::u<512> sum = 0;
      [[tapa::unroll]] for (int lane = 0; lane < 8; ++lane) {
        const uint64_t x_lane =
            static_cast<uint64_t>(x(64 * lane + 63, 64 * lane));
        const uint64_t w_lane =
            static_cast<uint64_t>(w(64 * lane + 63, 64 * lane));
        sum(64 * lane + 63, 64 * lane) =
            x_lane + w_lane + static_cast<uint64_t>(bias);
      }
      stage_q.write(sum);
      ++idx;
    }
  }
}

void PostMixStage(tapa::istream<tapa::u<512>>& stage_q,
                  tapa::ostream<tapa::u<512>>& resp) {
  [[tapa::pipeline(1)]] for (;;) {
    tapa::u<512> v;
    if (stage_q.try_read(v)) {
      tapa::u<512> out = 0;
      [[tapa::unroll]] for (int lane = 0; lane < 8; ++lane) {
        const uint64_t word =
            static_cast<uint64_t>(v(64 * lane + 63, 64 * lane));
        out(64 * lane + 63, 64 * lane) = word ^ (kHybridLaneXorStep * lane);
      }
      resp.write(out);
    }
  }
}

void P2pHybridLinear(tapa::mmap<const tapa::u<512>> weights,
                     tapa::istream<tapa::u<512>>& req,
                     tapa::ostream<tapa::u<512>>& resp, uint32_t bias) {
  tapa::stream<tapa::u<512>, 8> stage_q("stage_q");
  tapa::task()
      .invoke<tapa::detach>(LoadAndAddWeights, weights, req, stage_q, bias)
      .invoke<tapa::detach>(PostMixStage, stage_q, resp);
}

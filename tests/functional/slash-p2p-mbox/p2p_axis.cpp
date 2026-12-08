#include "p2p_axis.h"

#include <cstdint>

void AxisFrameAccum(tapa::istream<AxisBeat>& req,
                    tapa::ostream<AxisBeat>& resp) {
  uint64_t beat_in_frame = 0;
  [[tapa::pipeline(1)]] for (;;) {
    AxisBeat in;
    if (req.try_read(in)) {
      AxisBeat out;
      tapa::u<512> payload = 0;
      [[tapa::unroll]] for (int lane = 0; lane < 8; ++lane) {
        const uint64_t word =
            static_cast<uint64_t>(in.data(64 * lane + 63, 64 * lane));
        const uint64_t transformed = (word ^ kAxisXorMask) + beat_in_frame;
        payload(64 * lane + 63, 64 * lane) = transformed;
      }
      out.data = payload;
      out.keep = in.keep;
      out.strb = in.strb;
      out.last = in.last;
      resp.write(out);
      beat_in_frame = (in.last != 0) ? 0ULL : (beat_in_frame + 1ULL);
    }
  }
}

void P2pAxisEcho(tapa::istream<AxisBeat>& req, tapa::ostream<AxisBeat>& resp) {
  tapa::task().invoke<tapa::detach>(AxisFrameAccum, req, resp);
}

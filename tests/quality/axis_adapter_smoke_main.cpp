// Behavior smoke test for the AXIS <-> stream adapters. The clock is driven
// here rather than in SystemVerilog so the verilated model needs no delay
// controls, and therefore no C++20 coroutine support to build.

#include <cstdio>
#include <cstdlib>
#include <memory>

#include <verilated.h>

#include "Vtb.h"

namespace {

std::unique_ptr<Vtb> top;
int failures = 0;
constexpr unsigned kEot = 1u << TEST_DATA_WIDTH;
constexpr unsigned kAxisBits = ((TEST_DATA_WIDTH + 7) / 8) * 8;
constexpr unsigned kPadding = ((1u << kAxisBits) - 1) & ~(kEot - 1);

void check(bool cond, const char* msg) {
  if (!cond) {
    std::fprintf(stderr, "FAIL: %s\n", msg);
    ++failures;
  }
}

// Settle combinational logic against the inputs driven so far.
void settle() { top->eval(); }

// One clock cycle, returning with the clock low so the next stimulus is
// applied well before the following rising edge.
void tick() {
  top->clk = 1;
  top->eval();
  top->clk = 0;
  top->eval();
}

}  // namespace

int main(int argc, char** argv) {
  Verilated::commandArgs(argc, argv);
  top = std::make_unique<Vtb>();

  top->clk = 0;
  top->reset = 1;
  top->s_axis_tdata = 0;
  top->s_axis_tvalid = 0;
  top->s_axis_tlast = 0;
  top->m_stream_read = 0;
  top->s_stream_din = 0;
  top->s_stream_write = 0;
  top->m_axis_tready = 0;
  top->s_raw_din = 0;
  top->s_raw_write = 0;
  top->m_raw_tready = 0;
  top->s_pkt_tdata = 0;
  top->s_pkt_tkeep = 0;
  top->s_pkt_tstrb = 0;
  top->s_pkt_tvalid = 0;
  top->s_pkt_tlast = 0;
  top->pkt_hold = 0;
  top->m_pkt_tready = 0;
  settle();
  tick();
  tick();
  top->reset = 0;

  // stream -> AXIS: a write is visible on the AXIS side one cycle later.
  top->s_stream_din = (kEot | 0x55);
  top->s_stream_write = 1;
  top->m_axis_tready = 0;
  settle();
  check(top->m_axis_tvalid == 0, "stream_to_axis is registered");

  tick();
  check(top->m_axis_tvalid == 1, "stream_to_axis first beat visible");
  check((top->m_axis_tlast << TEST_DATA_WIDTH | top->m_axis_tdata) ==
            (kEot | 0x55),
        "stream_to_axis first beat payload");
  top->s_stream_write = 0;
  for (int i = 0; i < 4; ++i) {
    tick();
    check(top->m_axis_tvalid && top->m_axis_tlast && top->m_axis_tdata == 0x55,
          "AXIS payload holds under backpressure with zero padding");
  }

  top->m_axis_tready = 1;
  tick();
  check(top->m_axis_tvalid == 0, "stream_to_axis drained");

  // AXIS -> stream: a beat is visible on the stream side one cycle later.
  top->s_axis_tdata = kPadding | 0x11;
  top->s_axis_tlast = 1;
  top->s_axis_tvalid = 1;
  top->m_stream_read = 0;
  settle();
  check(top->m_stream_empty_n == 0, "axis_to_stream is registered");

  tick();
  check(top->m_stream_empty_n == 1, "axis_to_stream first beat visible");
  check(top->m_stream_dout == (kEot | 0x11),
        "axis_to_stream first beat payload");
  top->s_axis_tvalid = 0;
  for (int i = 0; i < 4; ++i) {
    tick();
    check(top->m_stream_empty_n && top->m_stream_dout == (kEot | 0x11),
          "FIFO payload holds under backpressure; input padding is discarded");
  }

  top->m_stream_read = 1;
  tick();
  check(top->m_stream_empty_n == 0, "axis_to_stream drained");

  // PROPAGATE_EOT=0 raw SLASH adapter: drops EoT sentinel beats and keeps
  // TLAST=0.
  top->s_raw_din = kEot | 0x33;
  top->s_raw_write = 1;
  tick();
  top->s_raw_write = 0;
  check(top->m_raw_tvalid == 0, "raw adapter drops EoT sentinel beat");

  top->s_raw_din = 0x42;
  top->s_raw_write = 1;
  top->m_raw_tready = 0;
  tick();
  top->s_raw_write = 0;
  check(top->m_raw_tvalid == 1, "raw adapter passes normal beat");
  check(top->m_raw_tlast == 0 && top->m_raw_tdata == 0x42,
        "raw adapter drives TLAST=0 with intact payload");
  top->m_raw_tready = 1;
  tick();
  check(top->m_raw_tvalid == 0, "raw adapter drained");

  // Packet adapter wire layout + round-trip: verify exact Vitis HLS aggregate
  // stream bit positions on both the parameterized width and the
  // 512-bit/666-bit SLASH `tapa::axis<u<512>>` specialization before draining
  // through pkt_out.
  constexpr unsigned kKeepMask = (1u << ((TEST_DATA_WIDTH + 7) / 8)) - 1u;
  constexpr unsigned kTestKeep = (0x5u & kKeepMask) ? (0x5u & kKeepMask) : 1u;
  constexpr unsigned kTestStrb = (0x3u & kKeepMask) ? (0x3u & kKeepMask) : 1u;
  top->s_pkt_tdata = kPadding | 0x6A;
  top->s_pkt_tkeep = kTestKeep;
  top->s_pkt_tstrb = kTestStrb;
  top->s_pkt_tlast = 1;
  top->s_pkt_tvalid = 1;
  top->pkt_hold = 1;
  top->m_pkt_tready = 0;
  tick();
  top->s_pkt_tvalid = 0;
  check(top->pkt_wire_valid == 1, "packet adapter intermediate stream valid");
  check(top->pkt_wire_data == 0x6A, "packet stream wire [W-1:0] == data");
  check(top->pkt_wire_keep == kTestKeep,
        "packet stream wire [W+K-1:W] == keep");
  check(top->pkt_wire_strb == kTestStrb,
        "packet stream wire [W+2K-1:W+K] == strb");
  check(top->pkt_wire_last == 1, "packet stream wire [W+2K+8] == last");
  check(top->pkt_wire_pad_zero == 1,
        "packet stream wire user/id/dest/eot bits are zero");
  check(
      top->pkt512_wire_valid == 1 && top->pkt512_wire_ok == 1,
      "512-bit packet stream wire matches exact 666-bit HLS aggregate layout");

  top->pkt_hold = 0;
  settle();
  tick();
  check(top->m_pkt_tvalid == 1, "packet adapter round-trip visible");
  check(top->m_pkt_tdata == 0x6A, "packet adapter preserves TDATA");
  check(top->m_pkt_tkeep == kTestKeep, "packet adapter preserves TKEEP");
  check(top->m_pkt_tstrb == kTestStrb, "packet adapter preserves TSTRB");
  check(top->m_pkt_tlast == 1, "packet adapter preserves TLAST");
  check(top->pkt512_out_valid == 1 && top->pkt512_out_ok == 1,
        "512-bit packet adapter round-trip preserves TDATA/TKEEP/TSTRB/TLAST");
  top->m_pkt_tready = 1;
  tick();
  check(top->m_pkt_tvalid == 0 && top->pkt512_out_valid == 0,
        "packet adapter drained");

  top->final();
  // Destroy the model here: at static-destruction time Verilator's global
  // context is already gone, and ~Vtb would abort reaching for it.
  top.reset();
  if (failures != 0) {
    std::fprintf(stderr, "%d check(s) failed\n", failures);
    return EXIT_FAILURE;
  }
  std::puts("PASS");
  return EXIT_SUCCESS;
}

`timescale 1ns/1ps

// Port-exposing wrapper around both AXIS adapters. Stimulus and checks live
// in axis_adapter_smoke_main.cpp: driving the clock from C++ keeps the model
// free of delay controls, so Verilator builds it without --timing and thus
// without a C++20 compiler (the CI image is bionic with gcc-7).
module tb #(
    parameter DATA_WIDTH = 8,
    parameter KEEP_WIDTH = (DATA_WIDTH + 7) / 8,
    parameter AXIS_WIDTH = KEEP_WIDTH * 8,
    parameter PKT_STREAM_WIDTH = DATA_WIDTH + (2 * KEEP_WIDTH) + 26
) (
    input  wire       clk,
    input  wire       reset,

    input  wire [AXIS_WIDTH-1:0] s_axis_tdata,
    input  wire       s_axis_tvalid,
    input  wire       s_axis_tlast,
    output wire [DATA_WIDTH:0] m_stream_dout,
    output wire       m_stream_empty_n,
    input  wire       m_stream_read,

    input  wire [DATA_WIDTH:0] s_stream_din,
    input  wire       s_stream_write,
    output wire [AXIS_WIDTH-1:0] m_axis_tdata,
    output wire       m_axis_tvalid,
    input  wire       m_axis_tready,
    output wire       m_axis_tlast,

    input  wire [DATA_WIDTH:0] s_raw_din,
    input  wire       s_raw_write,
    output wire [AXIS_WIDTH-1:0] m_raw_tdata,
    output wire       m_raw_tvalid,
    input  wire       m_raw_tready,
    output wire       m_raw_tlast,

    input  wire [AXIS_WIDTH-1:0] s_pkt_tdata,
    input  wire [KEEP_WIDTH-1:0] s_pkt_tkeep,
    input  wire [KEEP_WIDTH-1:0] s_pkt_tstrb,
    input  wire       s_pkt_tvalid,
    input  wire       s_pkt_tlast,
    input  wire       pkt_hold,
    output wire       pkt_wire_valid,
    output wire [DATA_WIDTH-1:0] pkt_wire_data,
    output wire [KEEP_WIDTH-1:0] pkt_wire_keep,
    output wire [KEEP_WIDTH-1:0] pkt_wire_strb,
    output wire       pkt_wire_last,
    output wire       pkt_wire_pad_zero,
    output wire       pkt512_wire_valid,
    output wire       pkt512_wire_ok,
    output wire       pkt512_out_valid,
    output wire       pkt512_out_ok,
    output wire [AXIS_WIDTH-1:0] m_pkt_tdata,
    output wire [KEEP_WIDTH-1:0] m_pkt_tkeep,
    output wire [KEEP_WIDTH-1:0] m_pkt_tstrb,
    output wire       m_pkt_tvalid,
    input  wire       m_pkt_tready,
    output wire       m_pkt_tlast
);

  axis_to_stream_adapter #(.DATA_WIDTH(DATA_WIDTH)) axis_to_stream (
    .clk(clk),
    .reset(reset),
    .s_axis_tdata(s_axis_tdata),
    .s_axis_tvalid(s_axis_tvalid),
    .s_axis_tready(),
    .s_axis_tlast(s_axis_tlast),
    .m_stream_dout(m_stream_dout),
    .m_stream_empty_n(m_stream_empty_n),
    .m_stream_read(m_stream_read)
  );

  stream_to_axis_adapter #(.DATA_WIDTH(DATA_WIDTH)) stream_to_axis (
    .clk(clk),
    .reset(reset),
    .s_stream_din(s_stream_din),
    .s_stream_full_n(),
    .s_stream_write(s_stream_write),
    .m_axis_tdata(m_axis_tdata),
    .m_axis_tvalid(m_axis_tvalid),
    .m_axis_tready(m_axis_tready),
    .m_axis_tlast(m_axis_tlast)
  );

  stream_to_axis_adapter #(
    .DATA_WIDTH(DATA_WIDTH),
    .PROPAGATE_EOT(0)
  ) raw_stream_to_axis (
    .clk(clk),
    .reset(reset),
    .s_stream_din(s_raw_din),
    .s_stream_full_n(),
    .s_stream_write(s_raw_write),
    .m_axis_tdata(m_raw_tdata),
    .m_axis_tvalid(m_raw_tvalid),
    .m_axis_tready(m_raw_tready),
    .m_axis_tlast(m_raw_tlast)
  );

  wire [PKT_STREAM_WIDTH-1:0] pkt_stream_word;
  wire pkt_stream_empty_n;
  wire pkt_stream_full_n;
  wire pkt_stream_xfer = pkt_stream_empty_n & pkt_stream_full_n & ~pkt_hold;

  assign pkt_wire_valid = pkt_stream_empty_n;
  assign pkt_wire_data = pkt_stream_word[DATA_WIDTH-1:0];
  assign pkt_wire_keep = pkt_stream_word[DATA_WIDTH + KEEP_WIDTH - 1 : DATA_WIDTH];
  assign pkt_wire_strb =
      pkt_stream_word[DATA_WIDTH + (2 * KEEP_WIDTH) - 1 : DATA_WIDTH + KEEP_WIDTH];
  assign pkt_wire_last = pkt_stream_word[DATA_WIDTH + (2 * KEEP_WIDTH) + 8];
  assign pkt_wire_pad_zero =
      (pkt_stream_word[DATA_WIDTH + (2 * KEEP_WIDTH) + 7 : DATA_WIDTH + (2 * KEEP_WIDTH)] == 8'd0) &&
      (pkt_stream_word[DATA_WIDTH + (2 * KEEP_WIDTH) + 24 : DATA_WIDTH + (2 * KEEP_WIDTH) + 9] == 16'd0) &&
      (pkt_stream_word[PKT_STREAM_WIDTH - 1] == 1'b0);

  axis_pkt_to_stream_adapter #(.DATA_WIDTH(DATA_WIDTH)) pkt_in (
    .clk(clk),
    .reset(reset),
    .s_axis_tdata(s_pkt_tdata),
    .s_axis_tkeep(s_pkt_tkeep),
    .s_axis_tstrb(s_pkt_tstrb),
    .s_axis_tvalid(s_pkt_tvalid),
    .s_axis_tready(),
    .s_axis_tlast(s_pkt_tlast),
    .m_stream_dout(pkt_stream_word),
    .m_stream_empty_n(pkt_stream_empty_n),
    .m_stream_read(pkt_stream_xfer)
  );

  stream_to_axis_pkt_adapter #(.DATA_WIDTH(DATA_WIDTH)) pkt_out (
    .clk(clk),
    .reset(reset),
    .s_stream_din(pkt_stream_word),
    .s_stream_full_n(pkt_stream_full_n),
    .s_stream_write(pkt_stream_xfer),
    .m_axis_tdata(m_pkt_tdata),
    .m_axis_tkeep(m_pkt_tkeep),
    .m_axis_tstrb(m_pkt_tstrb),
    .m_axis_tvalid(m_pkt_tvalid),
    .m_axis_tready(m_pkt_tready),
    .m_axis_tlast(m_pkt_tlast)
  );

  // Pin the exact 666-bit Vitis HLS `elem_t<tapa::axis<u<512>, 0, 0, 0>>`
  // aggregate bit offsets used by SLASH 512-bit `p2p_mbox` packet streams:
  //   [511:0]=data, [575:512]=keep, [639:576]=strb, [647:640]=user(0),
  //   [648]=last, [664:649]={dest,id}(0), [665]=eot(0).
  localparam [511:0] PKT512_EXP_DATA =
      {64'hFEDC_BA98_7654_3210, 64'h0123_4567_89AB_CDEF,
       64'hCAFE_BABE_DEAD_BEEF, 64'h1357_9BDF_2468_ACE0,
       64'hAAAA_5555_F0F0_0F0F, 64'h1111_2222_3333_4444,
       64'h5555_6666_7777_8888, 64'h9999_AAAA_BBBB_CC6A};
  localparam [63:0] PKT512_EXP_KEEP = 64'hA5A5_5A5A_F00F_0FF0;
  localparam [63:0] PKT512_EXP_STRB = 64'h1234_5678_9ABC_DEF0;

  wire [665:0] pkt512_word;
  wire pkt512_empty_n;
  wire pkt512_full_n;
  wire pkt512_xfer = pkt512_empty_n & pkt512_full_n & ~pkt_hold;
  wire [511:0] m_pkt512_tdata;
  wire [63:0] m_pkt512_tkeep;
  wire [63:0] m_pkt512_tstrb;
  wire m_pkt512_tlast;

  axis_pkt_to_stream_adapter #(.DATA_WIDTH(512)) pkt512_in (
    .clk(clk),
    .reset(reset),
    .s_axis_tdata({PKT512_EXP_DATA[511:8], s_pkt_tdata[7:0]}),
    .s_axis_tkeep(PKT512_EXP_KEEP),
    .s_axis_tstrb(PKT512_EXP_STRB),
    .s_axis_tvalid(s_pkt_tvalid),
    .s_axis_tready(),
    .s_axis_tlast(s_pkt_tlast),
    .m_stream_dout(pkt512_word),
    .m_stream_empty_n(pkt512_empty_n),
    .m_stream_read(pkt512_xfer)
  );

  stream_to_axis_pkt_adapter #(.DATA_WIDTH(512)) pkt512_out (
    .clk(clk),
    .reset(reset),
    .s_stream_din(pkt512_word),
    .s_stream_full_n(pkt512_full_n),
    .s_stream_write(pkt512_xfer),
    .m_axis_tdata(m_pkt512_tdata),
    .m_axis_tkeep(m_pkt512_tkeep),
    .m_axis_tstrb(m_pkt512_tstrb),
    .m_axis_tvalid(pkt512_out_valid),
    .m_axis_tready(m_pkt_tready),
    .m_axis_tlast(m_pkt512_tlast)
  );

  assign pkt512_wire_valid = pkt512_empty_n;
  assign pkt512_wire_ok =
      (pkt512_word[511:0] == PKT512_EXP_DATA) &&
      (pkt512_word[575:512] == PKT512_EXP_KEEP) &&
      (pkt512_word[639:576] == PKT512_EXP_STRB) &&
      (pkt512_word[647:640] == 8'd0) &&
      (pkt512_word[648] == 1'b1) &&
      (pkt512_word[664:649] == 16'd0) &&
      (pkt512_word[665] == 1'b0);
  assign pkt512_out_ok =
      (m_pkt512_tdata == PKT512_EXP_DATA) &&
      (m_pkt512_tkeep == PKT512_EXP_KEEP) &&
      (m_pkt512_tstrb == PKT512_EXP_STRB) &&
      (m_pkt512_tlast == 1'b1);

endmodule

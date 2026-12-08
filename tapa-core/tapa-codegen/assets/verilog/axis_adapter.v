`default_nettype none

module axis_to_stream_adapter #(
  parameter DATA_WIDTH = 32,
  parameter AXIS_WIDTH = ((DATA_WIDTH + 7) / 8) * 8
) (
  input  wire                  clk,
  input  wire                  reset,
  input  wire [AXIS_WIDTH-1:0] s_axis_tdata,
  input  wire                  s_axis_tvalid,
  output wire                  s_axis_tready,
  input  wire                  s_axis_tlast,

  output wire [DATA_WIDTH:0]   m_stream_dout,
  output wire                  m_stream_empty_n,
  input  wire                  m_stream_read
);

  fifo #(
    .DATA_WIDTH(DATA_WIDTH + 1),
    .ADDR_WIDTH(1),
    .DEPTH(2)
  ) fifo_unit (
    .clk        (clk),
    .reset      (reset),
    .if_full_n  (s_axis_tready),
    .if_write_ce(1'b1),
    .if_write   (s_axis_tvalid),
    .if_din     ({s_axis_tlast, s_axis_tdata[DATA_WIDTH-1:0]}),
    .if_empty_n (m_stream_empty_n),
    .if_read_ce (1'b1),
    .if_read    (m_stream_read),
    .if_dout    (m_stream_dout)
  );

endmodule

module stream_to_axis_adapter #(
  parameter DATA_WIDTH = 32,
  parameter AXIS_WIDTH = ((DATA_WIDTH + 7) / 8) * 8,
  parameter PROPAGATE_EOT = 1
) (
  input  wire                  clk,
  input  wire                  reset,
  input  wire [DATA_WIDTH:0]   s_stream_din,
  output wire                  s_stream_full_n,
  input  wire                  s_stream_write,

  output wire [AXIS_WIDTH-1:0] m_axis_tdata,
  output wire                  m_axis_tvalid,
  input  wire                  m_axis_tready,
  output wire                  m_axis_tlast
);

  wire [DATA_WIDTH:0] axis_payload;
  wire fifo_write = (PROPAGATE_EOT != 0)
                      ? s_stream_write
                      : (s_stream_write & ~s_stream_din[DATA_WIDTH]);

  fifo #(
    .DATA_WIDTH(DATA_WIDTH + 1),
    .ADDR_WIDTH(1),
    .DEPTH(2)
  ) fifo_unit (
    .clk        (clk),
    .reset      (reset),
    .if_full_n  (s_stream_full_n),
    .if_write_ce(1'b1),
    .if_write   (fifo_write),
    .if_din     (s_stream_din),
    .if_empty_n (m_axis_tvalid),
    .if_read_ce (1'b1),
    .if_read    (m_axis_tready),
    .if_dout    (axis_payload)
  );

  assign m_axis_tlast = (PROPAGATE_EOT != 0) ? axis_payload[DATA_WIDTH] : 1'b0;
  assign m_axis_tdata = {{(AXIS_WIDTH-DATA_WIDTH){1'b0}},
                         axis_payload[DATA_WIDTH-1:0]};

endmodule

module axis_pkt_to_stream_adapter #(
  parameter DATA_WIDTH = 512,
  parameter KEEP_WIDTH = (DATA_WIDTH + 7) / 8,
  parameter AXIS_WIDTH = KEEP_WIDTH * 8,
  parameter STREAM_WIDTH = DATA_WIDTH + (2 * KEEP_WIDTH) + 26
) (
  input  wire                    clk,
  input  wire                    reset,
  input  wire [AXIS_WIDTH-1:0]   s_axis_tdata,
  input  wire [KEEP_WIDTH-1:0]   s_axis_tkeep,
  input  wire [KEEP_WIDTH-1:0]   s_axis_tstrb,
  input  wire                    s_axis_tvalid,
  output wire                    s_axis_tready,
  input  wire                    s_axis_tlast,

  output wire [STREAM_WIDTH-1:0] m_stream_dout,
  output wire                    m_stream_empty_n,
  input  wire                    m_stream_read
);

  localparam ACTIVE_WIDTH = DATA_WIDTH + (2 * KEEP_WIDTH) + 1;
  wire [ACTIVE_WIDTH-1:0] pkt_out;

  fifo #(
    .DATA_WIDTH(ACTIVE_WIDTH),
    .ADDR_WIDTH(1),
    .DEPTH(2)
  ) fifo_unit (
    .clk        (clk),
    .reset      (reset),
    .if_full_n  (s_axis_tready),
    .if_write_ce(1'b1),
    .if_write   (s_axis_tvalid),
    .if_din     ({s_axis_tlast, s_axis_tstrb, s_axis_tkeep,
                  s_axis_tdata[DATA_WIDTH-1:0]}),
    .if_empty_n (m_stream_empty_n),
    .if_read_ce (1'b1),
    .if_read    (m_stream_read),
    .if_dout    (pkt_out)
  );

  // Vitis HLS `#pragma HLS aggregate ... bit` layout for
  // `elem_t<tapa::axis<T, 0, 0, 0>>`:
  //   {eot(1), dest(8), id(8), last(1), user(8), strb(K), keep(K), data(W)}
  assign m_stream_dout = {
    1'b0,
    8'd0,
    8'd0,
    pkt_out[ACTIVE_WIDTH-1],
    8'd0,
    pkt_out[ACTIVE_WIDTH-2:0]
  };

endmodule

module stream_to_axis_pkt_adapter #(
  parameter DATA_WIDTH = 512,
  parameter KEEP_WIDTH = (DATA_WIDTH + 7) / 8,
  parameter AXIS_WIDTH = KEEP_WIDTH * 8,
  parameter STREAM_WIDTH = DATA_WIDTH + (2 * KEEP_WIDTH) + 26
) (
  input  wire                    clk,
  input  wire                    reset,
  input  wire [STREAM_WIDTH-1:0] s_stream_din,
  output wire                    s_stream_full_n,
  input  wire                    s_stream_write,

  output wire [AXIS_WIDTH-1:0]   m_axis_tdata,
  output wire [KEEP_WIDTH-1:0]   m_axis_tkeep,
  output wire [KEEP_WIDTH-1:0]   m_axis_tstrb,
  output wire                    m_axis_tvalid,
  input  wire                    m_axis_tready,
  output wire                    m_axis_tlast
);

  localparam ACTIVE_WIDTH = DATA_WIDTH + (2 * KEEP_WIDTH) + 1;
  localparam LAST_BIT = DATA_WIDTH + (2 * KEEP_WIDTH) + 8;

  wire [ACTIVE_WIDTH-1:0] pkt_out;
  wire is_eot = s_stream_din[STREAM_WIDTH-1];

  fifo #(
    .DATA_WIDTH(ACTIVE_WIDTH),
    .ADDR_WIDTH(1),
    .DEPTH(2)
  ) fifo_unit (
    .clk        (clk),
    .reset      (reset),
    .if_full_n  (s_stream_full_n),
    .if_write_ce(1'b1),
    .if_write   (s_stream_write & ~is_eot),
    .if_din     ({s_stream_din[LAST_BIT],
                  s_stream_din[DATA_WIDTH + (2 * KEEP_WIDTH) - 1 : 0]}),
    .if_empty_n (m_axis_tvalid),
    .if_read_ce (1'b1),
    .if_read    (m_axis_tready),
    .if_dout    (pkt_out)
  );

  assign m_axis_tdata = {{(AXIS_WIDTH-DATA_WIDTH){1'b0}},
                         pkt_out[DATA_WIDTH-1:0]};
  assign m_axis_tkeep = pkt_out[DATA_WIDTH + KEEP_WIDTH - 1 : DATA_WIDTH];
  assign m_axis_tstrb =
      pkt_out[DATA_WIDTH + (2 * KEEP_WIDTH) - 1 : DATA_WIDTH + KEEP_WIDTH];
  assign m_axis_tlast = pkt_out[ACTIVE_WIDTH-1];

endmodule

`default_nettype wire

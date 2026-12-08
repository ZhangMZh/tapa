//! Top-task `control_s_axi` instantiation.

use tapa_protocol::{
    HANDSHAKE_CLK, HANDSHAKE_DONE, HANDSHAKE_IDLE, HANDSHAKE_READY, HANDSHAKE_RST, HANDSHAKE_START,
    S_AXI_LITE_CTRL_PORTS, S_AXI_NAME,
};
use tapa_rtl::builder::{AlwaysBlock, ContinuousAssign, Expr, ParamArg, PortArg, Statement};
use tapa_rtl::mutation::{reg, wire};

use crate::error::CodegenError;
use crate::state::views::{DesignView, ModuleTable};

const AUTOSTART_DONE: &str = "__tapa_autostart_done";

fn validate_slash_control_contract(
    task: &tapa_ir::Task,
    target: tapa_ir::Target,
    task_name: &str,
    top_instantiates_control_s_axi: bool,
    has_ap_start: bool,
) -> Result<(), CodegenError> {
    if target != tapa_ir::Target::XilinxSlash {
        return Ok(());
    }
    let expected_s_axi = task.has_s_axi_control(target);
    if expected_s_axi != top_instantiates_control_s_axi || (!expected_s_axi && has_ap_start) {
        return Err(CodegenError::ControlInterfaceMismatch {
            task: task_name.to_owned(),
            expected_s_axi,
            actual_s_axi: top_instantiates_control_s_axi,
            has_ap_start,
        });
    }
    Ok(())
}

/// Instantiate the top-level `control_s_axi` slave, or the one-shot reset
/// autostart driver for a self-starting `ap_ctrl_none` SLASH stream top.
/// The `top_instantiates_control_s_axi` predicate is staged by the driver
/// (its value cannot change between staging and this pass: no pass adds
/// or removes `s_axi_control_*` ports on the top module).
pub fn instantiate_top_control_s_axi(
    design: DesignView<'_>,
    modules: &mut ModuleTable<'_>,
    task_name: &str,
    top_instantiates_control_s_axi: bool,
) -> Result<(), CodegenError> {
    let design = design.design();
    let Some(task) = design.tasks.get(task_name) else {
        return Ok(());
    };
    let Some(mm) = modules.get_mut(task_name) else {
        return Ok(());
    };
    let has_ap_start = mm.inner.find_port(HANDSHAKE_START).is_some();
    validate_slash_control_contract(
        task,
        design.target,
        task_name,
        top_instantiates_control_s_axi,
        has_ap_start,
    )?;
    // The pass driver gates on is_top_task already.
    if !top_instantiates_control_s_axi {
        if !task.has_s_axi_control(design.target) {
            instantiate_self_starting_top_handshake(mm);
        }
        return Ok(());
    }

    let mut ports = vec![
        PortArg::new("ACLK", Expr::ident(HANDSHAKE_CLK)),
        PortArg::new("ARESET", Expr::ident(HANDSHAKE_RST)),
        PortArg::new("ACLK_EN", Expr::lit("1'b1")),
    ];
    for &axi_port in S_AXI_LITE_CTRL_PORTS {
        ports.push(PortArg::new(
            axi_port,
            Expr::ident(format!("{S_AXI_NAME}_{axi_port}")),
        ));
    }
    for &sig in &[
        HANDSHAKE_START,
        HANDSHAKE_DONE,
        HANDSHAKE_IDLE,
        HANDSHAKE_READY,
        "interrupt",
    ] {
        ports.push(PortArg::new(sig, Expr::ident(sig)));
    }

    for port in &task.ports {
        let sanitized = tapa_rtl::module::sanitize_array_name(&port.name);
        let ctrl_port_names = if port.cat.is_scalar() {
            let width = port.width.max(1);
            let _ = mm.add_signal(super::width_wire(&sanitized, width));
            vec![sanitized]
        } else if port.cat.is_mmap_like() {
            let mut offset = |name: String| {
                let _ = mm.add_signal(super::width_wire(&name, tapa_protocol::AXI_ADDR_WIDTH));
                name
            };
            if let Some(chan_count) = port.chan_count {
                (0..chan_count)
                    .map(|idx| offset(format!("{sanitized}_{idx}_offset")))
                    .collect()
            } else {
                vec![offset(format!("{sanitized}_offset"))]
            }
        } else if port.ring.is_some() {
            // A ring's registers (`rings` declares their wires); the kernel's
            // are always valid.
            let mut names = Vec::new();
            for register in super::rings::ring_registers(&port.name) {
                if !register.host_writes {
                    ports.push(PortArg::new(
                        format!("{}_ap_vld", register.name),
                        Expr::lit("1'b1"),
                    ));
                }
                names.push(register.name);
            }
            names
        } else {
            // Streams contribute no s_axilite control ports.
            Vec::new()
        };
        for ctrl_port_name in ctrl_port_names {
            ports.push(PortArg::new(
                ctrl_port_name.clone(),
                Expr::ident(ctrl_port_name),
            ));
        }
    }

    let inst = tapa_rtl::builder::ModuleInstance::new(
        format!("{task_name}_control_s_axi"),
        "control_s_axi_U",
    )
    .with_params(vec![
        ParamArg::new(
            "C_S_AXI_ADDR_WIDTH",
            Expr::ident("C_S_AXI_CONTROL_ADDR_WIDTH"),
        ),
        ParamArg::new(
            "C_S_AXI_DATA_WIDTH",
            Expr::ident("C_S_AXI_CONTROL_DATA_WIDTH"),
        ),
    ])
    .with_ports(ports);
    mm.add_instance(inst);
    Ok(())
}

/// Drive the internal `ap_start`/`ap_done`/`ap_idle`/`ap_ready` handshake nets
/// of an `ap_ctrl_none` pure-stream detached top so its flat FSM or distributed
/// `tapa_global_controller` launches all detached children once after reset
/// (and after `flush_done` when floorplanned).
fn instantiate_self_starting_top_handshake(mm: &mut tapa_rtl::mutation::MutableModule) {
    for sig in [
        HANDSHAKE_START,
        HANDSHAKE_DONE,
        HANDSHAKE_IDLE,
        HANDSHAKE_READY,
    ] {
        let _ = mm.add_signal(wire(sig));
    }
    let _ = mm.add_signal(reg(AUTOSTART_DONE));
    mm.add_assign(ContinuousAssign::new(
        Expr::ident(HANDSHAKE_START),
        Expr::logical_not(Expr::ident(AUTOSTART_DONE)),
    ));
    mm.add_always(AlwaysBlock::posedge(
        HANDSHAKE_CLK,
        vec![Statement::If {
            cond: Expr::ident(HANDSHAKE_RST),
            then_body: vec![Statement::NonblockingAssign {
                lhs: Expr::ident(AUTOSTART_DONE),
                rhs: Expr::lit("1'b0"),
            }],
            else_body: vec![Statement::If {
                cond: Expr::ident(HANDSHAKE_READY),
                then_body: vec![Statement::NonblockingAssign {
                    lhs: Expr::ident(AUTOSTART_DONE),
                    rhs: Expr::lit("1'b1"),
                }],
                else_body: vec![],
            }],
        }],
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtl_state::TopologyWithRtl;
    use tapa_rtl::VerilogModule;

    #[test]
    fn self_starting_slash_top_emits_one_shot_autostart_without_s_axi_control() {
        let design = crate::design_from_fixture_json(serde_json::json!({
            "top": "Top",
            "target": "xilinx-slash",
            "tasks": {
                "Top": {
                    "readable_name": "Top",
                    "self_starting": true,
                    "level": "upper",
                    "srcs": ["Top.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "istream", "name": "in_s", "type": "tapa::axis<tapa::u<512>>", "width": 512, "axis_packet": true},
                        {"cat": "ostream", "name": "out_s", "type": "tapa::axis<tapa::u<512>>", "width": 512, "axis_packet": true}
                    ],
                    "tasks": {
                        "Loopback": [{
                            "step": -1,
                            "args": {
                                "in_s": {"arg": "in_s", "cat": "istream"},
                                "out_s": {"arg": "out_s", "cat": "ostream"}
                            }
                        }]
                    },
                    "fifos": {
                        "in_s": {"consumed_by": ["Loopback", 0]},
                        "out_s": {"produced_by": ["Loopback", 0]}
                    }
                },
                "Loopback": {
                    "readable_name": "Loopback",
                    "level": "lower",
                    "srcs": ["Top.cpp"], "include_dirs": [], "defines": [],
                    "synth": "hls",
                    "ports": [
                        {"cat": "istream", "name": "in_s", "type": "tapa::axis<tapa::u<512>>", "width": 512, "axis_packet": true},
                        {"cat": "ostream", "name": "out_s", "type": "tapa::axis<tapa::u<512>>", "width": 512, "axis_packet": true}
                    ],
                    "tasks": {},
                    "fifos": {}
                }
            }
        }));
        let mut state = TopologyWithRtl::new(design);
        state
            .attach_module(
                "Top",
                VerilogModule::parse(
                    "module Top(\
                       input wire ap_clk, input wire ap_rst_n,\
                       input wire [511:0] in_s_TDATA, input wire in_s_TVALID, output wire in_s_TREADY,\
                       input wire [63:0] in_s_TKEEP, input wire [63:0] in_s_TSTRB, input wire [0:0] in_s_TLAST,\
                       output wire [511:0] out_s_TDATA, output wire out_s_TVALID, input wire out_s_TREADY,\
                       output wire [63:0] out_s_TKEEP, output wire [63:0] out_s_TSTRB, output wire [0:0] out_s_TLAST\
                     ); endmodule",
                )
                .unwrap(),
            )
            .unwrap();
        state
            .attach_module(
                "Loopback",
                VerilogModule::parse(
                    "module Loopback(\
                       input wire ap_clk, input wire ap_rst, input wire ap_start,\
                       output wire ap_done, output wire ap_idle, output wire ap_ready,\
                       input wire [665:0] in_s_s_dout, input wire in_s_s_empty_n, output wire in_s_s_read,\
                       output wire [665:0] out_s_s_din, input wire out_s_s_full_n, output wire out_s_s_write\
                     ); endmodule",
                )
                .unwrap(),
            )
            .unwrap();
        assert!(!state.top_instantiates_control_s_axi());
        crate::generate_rtl(&mut state).unwrap();
        let emitted = state.module_map["Top"].emit().unwrap();
        assert!(emitted.contains(AUTOSTART_DONE), "got:\n{emitted}");
        assert!(
            emitted.contains("assign ap_start = (!__tapa_autostart_done)")
                || emitted.contains("assign ap_start = !__tapa_autostart_done"),
            "got:\n{emitted}"
        );
        assert!(
            emitted.contains("axis_pkt_to_stream_adapter"),
            "got:\n{emitted}"
        );
        assert!(
            emitted.contains("stream_to_axis_pkt_adapter"),
            "got:\n{emitted}"
        );
        assert!(!emitted.contains("control_s_axi_U"), "got:\n{emitted}");
    }
}

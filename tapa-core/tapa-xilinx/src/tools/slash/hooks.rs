//! Generated SLASH pre-synthesis and pre-placement hooks.

use std::fmt::Write;

pub(super) const HOOK_NAME: &str = "tapa_pre_synth.tcl";
pub(super) const PLACE_HOOK_NAME: &str = "tapa_pre_place.tcl";
pub(super) const FLOORPLAN_XDC_NAME: &str = "floorplan.xdc";
pub(super) const CONTROL_COVERAGE_NAME: &str = "control-coverage.tsv";

pub(super) fn pre_place_hook(
    floorplan_kernel_instance: Option<&str>,
    has_hbm: bool,
    p2p_mbox_slr: Option<u32>,
    has_p2p: bool,
) -> String {
    let p2p_slr = p2p_mbox_slr.map_or_else(String::new, |slr| format!("SLR{slr}"));
    let mut hook = include_str!("pre_place.tcl")
        .replace("@TAPA_HAS_HBM@", if has_hbm { "1" } else { "0" })
        .replace("@TAPA_HAS_P2P@", if has_p2p { "1" } else { "0" })
        .replace("@TAPA_P2P_SLR@", &p2p_slr);
    if let Some(instance) = floorplan_kernel_instance {
        // On shells with the static HBM strip, slashkit's generated LATE
        // floorplan.xdc pins the entire kernel cell `top_i/slash/<instance>` to
        // SLR2 when config.cfg has no `[floorplan]` section. Clear that outer
        // assignment so TAPA's multi-SLR child assignments govern placement and
        // `ctrl_slr_pre_place.tcl` does not assume the control slave is in SLR2.
        let _ = write!(
            hook,
            "\nset tapa_kernel_cell [get_cells -quiet [list \"top_i/slash/{instance}\"]]\n\
             if {{[llength $tapa_kernel_cell]}} {{\n\
             \x20 reset_property -quiet USER_SLR_ASSIGNMENT $tapa_kernel_cell\n\
             }}\n\
             source [file join $tapa_place_hook_dir {FLOORPLAN_XDC_NAME}]\n"
        );
    }
    hook.push_str(include_str!("control_replication.tcl"));
    hook
}

pub(super) fn pre_synth_hook() -> String {
    // Attach to post-opt_design: slashkit overwrites STEPS.PLACE_DESIGN.TCL.PRE
    // with ctrl_slr_pre_place.tcl after sourcing pre-synth Tcl hooks, and
    // place_design runs immediately after opt_design.
    format!(
        "# TAPA: one generated hook for implementation constraints.\n\
         set tapa_hook_dir [file dirname [file normalize [info script]]]\n\
         # Match slashkit's implementation strategy before installing hooks. Its\n\
         # later assignment of the same strategy then preserves these properties.\n\
         set_property strategy Congestion_SSI_SpreadLogic_high [get_runs impl_1]\n\
         # Register the pre-placement script on post-opt_design.\n\
         set tapa_place_hook [file join $tapa_hook_dir {PLACE_HOOK_NAME}]\n\
         add_files -fileset utils_1 -norecurse $tapa_place_hook\n\
         set_property STEPS.OPT_DESIGN.TCL.POST [list [get_files [file tail $tapa_place_hook]]] [get_runs impl_1]\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_register_post_opt_hook_without_duplicate_hbm_slices_or_clock_overrides() {
        let hook = pre_synth_hook();
        assert!(hook.contains("strategy Congestion_SSI_SpreadLogic_high"));
        assert!(hook.contains("add_files -fileset utils_1"));
        assert!(hook.contains("STEPS.OPT_DESIGN.TCL.POST"));
        assert!(hook.contains("[get_files [file tail $tapa_place_hook]]"));
        assert!(!hook.contains("STEPS.PLACE_DESIGN.TCL.PRE"));
        assert!(!hook.contains("add_files -fileset constrs_1"));
        assert!(!hook.contains("create_clock"));
        assert!(!hook.contains("assign_bd_address"));
        assert!(!hook.contains("020200010000"));
        assert!(!hook.contains("tapa_hbm_slice"));
        assert!(!hook.contains("axi_register_slice"));

        let placement = pre_place_hook(Some("VecAdd_0"), true, Some(1), true);
        assert!(placement.contains("USER_SLR_ASSIGNMENT SLR2"));
        assert!(placement.contains("USER_SLR_ASSIGNMENT SLR1"));
        assert!(placement.contains("top_i/slash/p2p_mbox*"));
        assert!(placement.contains("top_i/slash/guard_p2p_mbox*"));
        assert!(placement.contains("top_i/slash/VecAdd_0"));
        assert!(placement.contains("reset_property -quiet USER_SLR_ASSIGNMENT"));
        assert!(placement.contains("source [file join $tapa_place_hook_dir floorplan.xdc]"));
        assert!(placement.contains("tapa_rm_uram_used > $tapa_rm_uram_capacity"));
        assert!(placement.contains("REF_NAME =~ \"URAM288*\" && IS_PRIMITIVE == 1"));
        assert!(placement.contains(
            "filter [get_nets -quiet -hierarchical -top_net_of_hierarchical_group] {TYPE == SIGNAL && FLAT_PIN_COUNT > 128}"
        ));
        assert!(placement.contains("control-coverage.tsv"));
        assert!(placement.contains("FORCE_MAX_FANOUT 64"));
        assert!(placement.ends_with(include_str!("control_replication.tcl")));

        let unfloorplanned = pre_place_hook(None, false, None, false);
        assert!(!unfloorplanned.contains("floorplan.xdc"));
        assert!(!unfloorplanned.contains("reset_property -quiet USER_SLR_ASSIGNMENT"));
        assert!(unfloorplanned.contains("if {\"\" ne \"\"}"));
    }
}

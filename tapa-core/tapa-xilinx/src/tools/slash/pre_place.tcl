# Keep the shell-facing HBM interconnect and resets next to their fixed NoC terminals.
set tapa_place_hook_dir [file dirname [file normalize [info script]]]
set tapa_hbm_bridges [get_cells -quiet {top_i/slash/hbm_sc_* top_i/slash/hbm_reset*}]
if {@TAPA_HAS_HBM@ && ![llength $tapa_hbm_bridges]} {
  error "TAPA V80 link could not resolve the shell HBM bridges"
}
if {[llength $tapa_hbm_bridges]} {
  set_property USER_SLR_ASSIGNMENT SLR2 $tapa_hbm_bridges
}
if {@TAPA_HAS_P2P@ && ![llength [get_cells -quiet top_i/slash/p2p_mbox_0]]} {
  error "TAPA V80 link could not resolve top_i/slash/p2p_mbox_0"
}
if {"@TAPA_P2P_SLR@" ne ""} {
  set tapa_p2p_cells [get_cells -quiet {top_i/slash/p2p_mbox* top_i/slash/guard_p2p_mbox* top_i/slash/p2p_pl_*}]
  if {[llength $tapa_p2p_cells]} {
    set_property USER_SLR_ASSIGNMENT @TAPA_P2P_SLR@ $tapa_p2p_cells
  }
}

# Check the optimized netlist against the actual RM inventory before placement.
set tapa_rm_urams [get_cells -quiet -hierarchical -filter {REF_NAME =~ "URAM288*" && IS_PRIMITIVE == 1 && (NAME =~ "*/slash/*" || NAME =~ "slash/*")}]
set tapa_rm_uram_sites [get_sites -of_objects [get_pblocks pblock_slash] -filter {SITE_TYPE =~ URAM288*}]
set tapa_rm_uram_used [llength $tapa_rm_urams]
set tapa_rm_uram_capacity [llength $tapa_rm_uram_sites]
if {$tapa_rm_uram_used > $tapa_rm_uram_capacity} {
  error "TAPA V80 RM needs $tapa_rm_uram_used URAM primitives, but the shell exposes $tapa_rm_uram_capacity sites"
}
puts "TAPA V80 RM URAM preflight: $tapa_rm_uram_used/$tapa_rm_uram_capacity; [llength $tapa_hbm_bridges] HBM cells assigned to SLR2"

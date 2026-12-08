//! `kernel.xml` port projection + `m_axi` bus-parameter block for
//! `tapa pack`.
//!
//! Projects task ports into kernel XML, expands channel arrays, and
//! emits bus parameters for every `m_axi` port.

use std::collections::BTreeMap;
use tapa_ir::{ArgCategory, Port, Target};
use tapa_protocol::AxiDirections;
use tapa_rtl::module::sanitize_array_name;
use tapa_xilinx::{KernelXmlPort, PortCategory};

/// Synthesized top-level M-AXI bus width and active directions read from the
/// prepared top Verilog module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RtlMAxiPort {
    pub data_width: Option<u32>,
    pub directions: AxiDirections,
}

/// Project a `tapa_ir::Port` list into the `KernelXmlPort` shape
/// `tapa_xilinx::emit_kernel_xml` expects, including the channel fan-out
/// unrolling for hmap ports.
///
/// `m_axi_bases` names the M-AXI ports the generated RTL actually declares,
/// each with its data width, which an M-AXI port states over the element's;
/// an empty map means "take the ports at their declared fan-out".
pub(super) fn build_kernel_xml_ports(
    ports: &[Port],
    m_axi_bases: &BTreeMap<String, RtlMAxiPort>,
) -> Vec<KernelXmlPort> {
    let mut out = Vec::<KernelXmlPort>::new();
    for port in ports {
        let category = match port.cat {
            // A ring in device memory, at the argument's own M-AXI port.
            _ if port.ring.is_some() => PortCategory::MAxi,
            ArgCategory::Scalar => PortCategory::Scalar,
            ArgCategory::Mmap | ArgCategory::AsyncMmap => PortCategory::MAxi,
            // A frame port never reaches a kernel boundary (graph validation).
            ArgCategory::Istream | ArgCategory::Istreams | ArgCategory::Iframes => {
                PortCategory::IStream
            }
            ArgCategory::Ostream | ArgCategory::Ostreams | ArgCategory::Oframes => {
                PortCategory::OStream
            }
        };
        // A ring's argument is the address of its elements.
        let ctype = if port.ring.is_some() {
            format!("{}*", port.ctype)
        } else {
            port.ctype.clone()
        };
        for name in projected_port_names(port, m_axi_bases) {
            let width = m_axi_bases.get(&name).and_then(|info| info.data_width);
            out.push(KernelXmlPort {
                name,
                category,
                width: width.unwrap_or(port.width),
                port: String::new(),
                ctype: ctype.clone(),
            });
        }
    }
    out
}

/// Add `HAS_BURST=0`, `SUPPORTS_NARROW_BURST=0`, and `READ_WRITE_MODE` to each
/// `m_axi` port.
pub(super) fn m_axi_param_block(
    ports: &[Port],
    m_axi_bases: &BTreeMap<String, RtlMAxiPort>,
) -> Vec<(String, Vec<(String, String)>)> {
    let mut out = Vec::<(String, Vec<(String, String)>)>::new();
    for port in ports {
        if !port.cat.is_mmap_like() && port.ring.is_none() {
            continue;
        }
        let fallback_directions = if port.ring.is_some() {
            if port.cat.is_input_stream() {
                AxiDirections::READ_ONLY
            } else {
                AxiDirections::WRITE_ONLY
            }
        } else if port.is_read_only_mmap() {
            AxiDirections::READ_ONLY
        } else {
            AxiDirections::READ_WRITE
        };
        for name in projected_port_names(port, m_axi_bases) {
            let directions = m_axi_bases
                .get(&name)
                .map_or(fallback_directions, |info| info.directions.non_empty());
            out.push((
                name,
                vec![
                    ("HAS_BURST".to_string(), "0".to_string()),
                    ("SUPPORTS_NARROW_BURST".to_string(), "0".to_string()),
                    (
                        "READ_WRITE_MODE".to_string(),
                        directions.ipxact_read_write_mode().to_string(),
                    ),
                ],
            ));
        }
    }
    out
}

/// The registers of the top's rings, after every argument, at the offsets
/// HLS gave them in the control slave `control_s_axi` (its Verilog).
pub(super) fn ring_register_ports(
    rings: &[tapa_ir::Ring],
    control_s_axi: &str,
) -> Result<Vec<KernelXmlPort>, String> {
    let offsets = tapa_protocol::control_register_offsets(control_s_axi);
    let mut out = Vec::new();
    for ring in rings {
        for register in tapa_ir::ring_registers(&ring.port) {
            let offset = offsets
                .get(&register.name.to_lowercase())
                .ok_or_else(|| format!("the control slave has no register `{}`", register.name))?;
            out.push(KernelXmlPort {
                name: register.name,
                category: PortCategory::Register {
                    offset: u64::from(*offset),
                },
                width: register.bits,
                port: String::new(),
                ctype: format!("uint{}_t", register.bits),
            });
        }
    }
    Ok(out)
}

fn projected_port_names(port: &Port, m_axi_bases: &BTreeMap<String, RtlMAxiPort>) -> Vec<String> {
    let base = sanitize_array_name(&port.name);
    let default_names = port.kernel_arg_names(Target::XilinxVitis);
    if !port.cat.is_mmap_like() {
        return default_names;
    }
    if m_axi_bases.contains_key(&base) {
        return vec![base];
    }
    let present: Vec<String> = default_names
        .iter()
        .filter(|name| m_axi_bases.contains_key(*name))
        .cloned()
        .collect();
    if present.is_empty() {
        default_names
    } else {
        present
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testutil::port;

    #[test]
    fn build_kernel_xml_ports_translates_categories() {
        let ports = vec![
            port("n", ArgCategory::Scalar, "int", 32),
            port("gmem", ArgCategory::Mmap, "int*", 512),
            port("i0", ArgCategory::Istream, "tapa::istream<int>", 32),
        ];
        let out = build_kernel_xml_ports(&ports, &BTreeMap::new());
        assert_eq!(out.len(), 3);
        assert!(matches!(out[0].category, PortCategory::Scalar));
        assert!(matches!(out[1].category, PortCategory::MAxi));
        assert!(matches!(out[2].category, PortCategory::IStream));
    }

    #[test]
    fn build_kernel_xml_ports_unrolls_chan_count() {
        let ports = vec![Port {
            chan_count: Some(3),
            ..port("gmem", ArgCategory::Mmap, "int*", 64)
        }];
        let out = build_kernel_xml_ports(&ports, &BTreeMap::new());
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].name, "gmem_0");
        assert_eq!(out[1].name, "gmem_1");
        assert_eq!(out[2].name, "gmem_2");
    }

    #[test]
    fn build_kernel_xml_ports_sanitizes_indexed_names() {
        let ports = vec![port("chan[0]", ArgCategory::Mmap, "int*", 64)];
        let out = build_kernel_xml_ports(&ports, &BTreeMap::new());
        assert_eq!(out[0].name, "chan_0");
        let block = m_axi_param_block(&ports, &BTreeMap::new());
        assert_eq!(block[0].0, "chan_0");
    }

    #[test]
    fn rtl_m_axi_bases_override_chan_count_unrolling() {
        let ports = vec![Port {
            chan_count: Some(2),
            ..port("mat_a", ArgCategory::Mmap, "int*", 512)
        }];
        let m_axi_bases = BTreeMap::from([(
            "mat_a".to_owned(),
            RtlMAxiPort {
                data_width: None,
                directions: AxiDirections::READ_WRITE,
            },
        )]);

        let xml_ports = build_kernel_xml_ports(&ports, &m_axi_bases);
        assert_eq!(xml_ports.len(), 1);
        assert_eq!(xml_ports[0].name, "mat_a");

        let block = m_axi_param_block(&ports, &m_axi_bases);
        assert_eq!(block.len(), 1);
        assert_eq!(block[0].0, "mat_a");
    }

    /// kernel.xml states an M-AXI port's bus as the RTL declares it: HLS
    /// gives a 96-bit element a 128-bit bus, which the link wires up.
    #[test]
    fn an_m_axi_port_states_its_rtl_data_width() {
        let ports = vec![port("vec", ArgCategory::Mmap, "Vec3*", 96)];
        let m_axi_bases = BTreeMap::from([(
            "vec".to_owned(),
            RtlMAxiPort {
                data_width: Some(128),
                directions: AxiDirections::READ_WRITE,
            },
        )]);
        assert_eq!(build_kernel_xml_ports(&ports, &m_axi_bases)[0].width, 128);
    }

    #[test]
    fn m_axi_param_block_emits_default_burst_params_for_mmap_only() {
        let ports = vec![
            port("n", ArgCategory::Scalar, "int", 32),
            port("gmem", ArgCategory::Mmap, "int*", 512),
            port("ro", ArgCategory::Mmap, "const int*", 512),
            port("wo", ArgCategory::Mmap, "int*", 512),
        ];
        let m_axi_bases = BTreeMap::from([(
            "wo".to_owned(),
            RtlMAxiPort {
                data_width: Some(512),
                directions: AxiDirections::WRITE_ONLY,
            },
        )]);
        let block = m_axi_param_block(&ports, &m_axi_bases);
        assert_eq!(block.len(), 3);
        assert_eq!(block[0].0, "gmem");
        assert!(block[0].1.iter().any(|(k, v)| k == "HAS_BURST" && v == "0"));
        assert!(block[0]
            .1
            .iter()
            .any(|(k, v)| k == "SUPPORTS_NARROW_BURST" && v == "0"));
        assert!(block[0]
            .1
            .iter()
            .any(|(k, v)| k == "READ_WRITE_MODE" && v == "READ_WRITE"));
        assert!(block[1]
            .1
            .iter()
            .any(|(k, v)| k == "READ_WRITE_MODE" && v == "READ_ONLY"));
        assert!(block[2]
            .1
            .iter()
            .any(|(k, v)| k == "READ_WRITE_MODE" && v == "WRITE_ONLY"));
    }
}

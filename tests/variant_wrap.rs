//! Tests for `rustylink::variant::wrap_block_in_variant_subsystem`.
//!
//! Builds a tiny `.slx` in memory (root system → subsystem `system_5`
//! containing `In1 → Ctrl → Out1`), wraps `Ctrl` into a two-choice label
//! variant subsystem, round-trips through `SlxArchive::write_to_file` +
//! `SlxArchive::from_file`, and asserts the resulting structure.

use indexmap::IndexMap;
use rustylink::model::*;
use rustylink::variant::{
    VariantChoice, VariantWrap, new_block, new_system, wrap_block_in_variant_subsystem,
};

const SYSTEM_PATH: &str = "simulink/systems/system_5.xml";
const ROOT_PATH: &str = "simulink/systems/system_root.xml";

fn props(entries: &[(&str, &str)]) -> IndexMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn endpoint(sid: &str, port_type: &str, port_index: u32) -> EndpointRef {
    EndpointRef {
        sid: sid.to_string(),
        port_type: port_type.to_string(),
        port_index,
    }
}

fn make_line(zorder: i64, src: EndpointRef, dst: EndpointRef) -> Line {
    let mut properties = IndexMap::new();
    properties.insert("ZOrder".to_string(), zorder.to_string());
    properties.insert(
        "Src".to_string(),
        format!("{}#{}:{}", src.sid, src.port_type, src.port_index),
    );
    properties.insert(
        "Dst".to_string(),
        format!("{}#{}:{}", dst.sid, dst.port_type, dst.port_index),
    );
    Line {
        name: None,
        zorder: Some(zorder.to_string()),
        src: Some(src),
        dst: Some(dst),
        points: Vec::new(),
        labels: None,
        branches: Vec::new(),
        properties,
    }
}

/// The block being wrapped: a CFunction block with custom code and a
/// custom property, 1 in / 1 out.
fn make_wrapped_block() -> Block {
    let mut b = new_block("CFunction", "Ctrl", Some("20".into()), 1, 1);
    b.properties = props(&[
        ("Position", "[200, 100, 280, 160]"),
        ("ZOrder", "5"),
        ("OutputCode", "y = u * 2;"),
        ("ShowName", "off"),
        ("CustomParam", "keepme"),
    ]);
    b.position = Some("[200, 100, 280, 160]".into());
    b.zorder = Some("5".into());
    b.c_function = Some(CFunctionCode {
        output_code: Some("y = u * 2;".into()),
        ..Default::default()
    });
    b
}

/// `system_5.xml`: In1 → Ctrl(20) → Out1.
fn make_subsystem() -> System {
    let mut sys = new_system();
    sys.properties = props(&[("SIDHighWatermark", "30")]);

    let mut inp = new_block("Inport", "In1", Some("21".into()), 0, 1);
    inp.properties = props(&[("Position", "[30, 120, 60, 134]")]);
    inp.position = Some("[30, 120, 60, 134]".into());

    let mut outp = new_block("Outport", "Out1", Some("22".into()), 1, 0);
    outp.properties = props(&[("Position", "[380, 120, 410, 134]")]);
    outp.position = Some("[380, 120, 410, 134]".into());

    sys.blocks = vec![inp, make_wrapped_block(), outp];
    sys.lines = vec![
        make_line(1, endpoint("21", "out", 1), endpoint("20", "in", 1)),
        make_line(2, endpoint("20", "out", 1), endpoint("22", "in", 1)),
    ];
    sys
}

/// `system_root.xml`: Plant(10) → system_5.
fn make_root() -> System {
    let mut sys = new_system();
    sys.properties = props(&[("SIDHighWatermark", "40")]);
    let mut plant = new_block("SubSystem", "Plant", Some("10".into()), 1, 1);
    plant.system_ref = Some("system_5".into());
    plant.properties = props(&[("Position", "[100, 100, 200, 160]"), ("ZOrder", "1")]);
    plant.position = Some("[100, 100, 200, 160]".into());
    plant.zorder = Some("1".into());
    sys.blocks = vec![plant];
    sys
}

fn write_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("model.slx");
    let archive = SlxArchive {
        entries: vec![
            SlxArchiveEntry {
                path: ROOT_PATH.to_string(),
                content: SlxContent::SystemXml(Box::new(make_root())),
                compressed: true,
            },
            SlxArchiveEntry {
                path: SYSTEM_PATH.to_string(),
                content: SlxContent::SystemXml(Box::new(make_subsystem())),
                compressed: true,
            },
        ],
        relationships: Default::default(),
    };
    archive.write_to_file(&path).unwrap();
    (dir, path)
}

fn block_by_sid<'a>(sys: &'a System, sid: &str) -> Option<&'a Block> {
    sys.blocks.iter().find(|b| b.sid.as_deref() == Some(sid))
}

fn block_by_prop<'a>(sys: &'a System, key: &str, value: &str) -> Option<&'a Block> {
    sys.blocks
        .iter()
        .find(|b| b.properties.get(key).map(|s| s.as_str()) == Some(value))
}

#[test]
fn vw_001_wrap_and_roundtrip() {
    let (_dir, path) = write_fixture();

    // Wrap Ctrl (sid 20) into a two-choice label variant subsystem.
    let mut archive = SlxArchive::from_file(&path).unwrap();
    let outcome = wrap_block_in_variant_subsystem(
        &mut archive,
        &VariantWrap {
            system_path: SYSTEM_PATH.to_string(),
            block_sid: "20".to_string(),
            active_label: "(sim)".to_string(),
            choices: vec![
                VariantChoice::clone_original("(sim)"),
                VariantChoice::clone_original("(codegen)"),
            ],
            block_path: None,
        },
    )
    .unwrap();

    assert!(
        outcome
            .variant_system_path
            .starts_with("simulink/systems/system_")
    );
    assert_eq!(outcome.choice_system_paths.len(), 2);
    assert_ne!(outcome.variant_block_sid, "20");

    let out_path = _dir.path().join("wrapped.slx");
    archive.write_to_file(&out_path).unwrap();

    // ── Re-parse and verify ────────────────────────────────────────────
    let reparsed = SlxArchive::from_file(&out_path).unwrap();

    // Parent system: variant block replaced Ctrl.
    let parent = reparsed.get_system(SYSTEM_PATH).unwrap();
    assert!(
        block_by_sid(parent, "20").is_none(),
        "old block must be gone"
    );
    let variant = block_by_sid(parent, &outcome.variant_block_sid)
        .expect("variant block must exist at allocated SID");
    assert_eq!(variant.block_type, "SubSystem");
    assert_eq!(variant.name, "Ctrl");
    assert_eq!(
        variant
            .properties
            .get("VariantControlMode")
            .map(|s| s.as_str()),
        Some("label")
    );
    assert_eq!(
        variant
            .properties
            .get("LabelModeActiveChoice")
            .map(|s| s.as_str()),
        Some("(sim)")
    );
    assert_eq!(
        variant.properties.get("Variant").map(|s| s.as_str()),
        Some("on")
    );
    // Same position/zorder/ports as the wrapped block.
    assert_eq!(variant.position.as_deref(), Some("[200, 100, 280, 160]"));
    assert_eq!(variant.zorder.as_deref(), Some("5"));
    assert_eq!(variant.port_counts.as_ref().unwrap().ins, Some(1));
    assert_eq!(variant.port_counts.as_ref().unwrap().outs, Some(1));
    let vref = variant.system_ref.as_deref().expect("system ref");
    assert_eq!(
        outcome.variant_system_path,
        format!("simulink/systems/{}.xml", vref)
    );

    // Parent lines now reference the variant block's SID.
    for line in &parent.lines {
        for ep in [line.src.as_ref(), line.dst.as_ref()].into_iter().flatten() {
            assert_ne!(ep.sid, "20", "line still references wrapped block");
        }
        let endpoints_hit_variant = [&line.src, &line.dst]
            .into_iter()
            .flatten()
            .any(|ep| ep.sid == outcome.variant_block_sid);
        assert!(
            endpoints_hit_variant,
            "expected a line endpoint at variant SID {}",
            outcome.variant_block_sid
        );
    }
    // Specifically: In1 → variant, variant → Out1.
    let l1 = &parent.lines[0];
    assert_eq!(l1.src.as_ref().unwrap().sid, "21");
    assert_eq!(l1.dst.as_ref().unwrap().sid, outcome.variant_block_sid);
    assert_eq!(l1.dst.as_ref().unwrap().port_index, 1);
    let l2 = &parent.lines[1];
    assert_eq!(l2.src.as_ref().unwrap().sid, outcome.variant_block_sid);
    assert_eq!(l2.dst.as_ref().unwrap().sid, "22");

    // SIDHighWatermark bumped past the new SID.
    let wm = parent.properties.get("SIDHighWatermark").unwrap();
    let wm_num: u64 = wm.parse().unwrap();
    let vsid_num: u64 = outcome.variant_block_sid.parse().unwrap();
    assert!(wm_num >= vsid_num, "watermark {wm} < sid {vsid_num}");

    // ── Variant system: interface + two labelled choice children ────────
    let vsys = reparsed.get_system(&outcome.variant_system_path).unwrap();
    let choice_sim = block_by_prop(vsys, "VariantControl", "(sim)").expect("(sim) choice child");
    let choice_codegen =
        block_by_prop(vsys, "VariantControl", "(codegen)").expect("(codegen) choice child");
    assert_eq!(choice_sim.block_type, "SubSystem");
    assert_eq!(
        choice_sim.system_ref.as_deref().unwrap(),
        outcome.choice_system_paths[0]
            .rsplit('/')
            .next()
            .unwrap()
            .trim_end_matches(".xml")
    );
    assert_eq!(
        choice_codegen.system_ref.as_deref().unwrap(),
        outcome.choice_system_paths[1]
            .rsplit('/')
            .next()
            .unwrap()
            .trim_end_matches(".xml")
    );
    // Interface blocks.
    assert!(vsys.blocks.iter().any(|b| b.block_type == "Inport"));
    assert!(vsys.blocks.iter().any(|b| b.block_type == "Outport"));
    // No drawn connections inside a variant subsystem.
    assert!(vsys.lines.is_empty());

    // ── Choice systems: clone content + wiring ──────────────────────────
    for (i, choice_path) in outcome.choice_system_paths.iter().enumerate() {
        let csys = reparsed.get_system(choice_path).unwrap();
        let clone = csys
            .blocks
            .iter()
            .find(|b| b.name == "Ctrl")
            .expect("cloned Ctrl block in choice system");
        assert_eq!(clone.block_type, "CFunction");
        // C-function properties survived the round trip.
        assert_eq!(
            clone.properties.get("OutputCode").map(|s| s.as_str()),
            Some("y = u * 2;")
        );
        assert_eq!(
            clone
                .c_function
                .as_ref()
                .and_then(|c| c.output_code.as_deref()),
            Some("y = u * 2;")
        );
        // Custom property survived too.
        assert_eq!(
            clone.properties.get("CustomParam").map(|s| s.as_str()),
            Some("keepme")
        );
        // Wiring: Inport → clone → Outport.
        let ins: Vec<_> = csys
            .blocks
            .iter()
            .filter(|b| b.block_type == "Inport")
            .collect();
        let outs: Vec<_> = csys
            .blocks
            .iter()
            .filter(|b| b.block_type == "Outport")
            .collect();
        assert_eq!(ins.len(), 1);
        assert_eq!(outs.len(), 1);
        let in_sid = ins[0].sid.as_deref().unwrap();
        let out_sid = outs[0].sid.as_deref().unwrap();
        let clone_sid = clone.sid.as_deref().unwrap();
        assert!(csys.lines.iter().any(|l| {
            l.src.as_ref().is_some_and(|e| e.sid == in_sid)
                && l.dst.as_ref().is_some_and(|e| e.sid == clone_sid)
        }));
        assert!(csys.lines.iter().any(|l| {
            l.src.as_ref().is_some_and(|e| e.sid == clone_sid)
                && l.dst.as_ref().is_some_and(|e| e.sid == out_sid)
        }));
        let _ = i;
    }

    // ── .rels files were generated for systems with <System Ref> ────────
    let rels6 = reparsed
        .entries
        .iter()
        .find(|e| e.path == "simulink/systems/_rels/system_6.xml.rels")
        .expect("rels for variant system");
    // (variant index is deterministic: first free after system_5 → 6)
    let SlxContent::Raw(bytes) = &rels6.content else {
        panic!("rels entry must be raw bytes");
    };
    let text = String::from_utf8(bytes.clone()).unwrap();
    for p in &outcome.choice_system_paths {
        let name = p.rsplit('/').next().unwrap().trim_end_matches(".xml");
        assert!(
            text.contains(&format!("Id=\"{}\"", name)),
            "rels missing {name}"
        );
    }
    let rels5 = reparsed
        .entries
        .iter()
        .find(|e| e.path == "simulink/systems/_rels/system_5.xml.rels")
        .expect("rels for parent system");
    let SlxContent::Raw(bytes5) = &rels5.content else {
        panic!()
    };
    let text5 = String::from_utf8(bytes5.clone()).unwrap();
    assert!(
        text5.contains("Id=\"system_6\""),
        "parent rels missing variant ref"
    );
}

#[test]
fn vw_002_custom_choice_content() {
    let (_dir, path) = write_fixture();
    let mut archive = SlxArchive::from_file(&path).unwrap();

    // Second choice supplies a fully custom system.
    let mut custom = new_system();
    custom.properties = props(&[("SIDHighWatermark", "9")]);
    let mut inp = new_block("Inport", "u", Some("1".into()), 0, 1);
    inp.properties = props(&[("Position", "[30, 40, 60, 54]")]);
    let mut gain = new_block("Gain", "CustomGain", Some("2".into()), 1, 1);
    gain.properties = props(&[("Gain", "3"), ("Position", "[150, 40, 200, 70]")]);
    gain.value = Some("3".into());
    let mut outp = new_block("Outport", "y", Some("3".into()), 1, 0);
    outp.properties = props(&[("Position", "[300, 40, 330, 54]")]);
    custom.blocks = vec![inp, gain, outp];
    custom.lines = vec![
        make_line(1, endpoint("1", "out", 1), endpoint("2", "in", 1)),
        make_line(2, endpoint("2", "out", 1), endpoint("3", "in", 1)),
    ];

    let outcome = wrap_block_in_variant_subsystem(
        &mut archive,
        &VariantWrap {
            system_path: SYSTEM_PATH.to_string(),
            block_sid: "20".to_string(),
            active_label: "(codegen)".to_string(),
            choices: vec![
                VariantChoice::clone_original("(sim)"),
                VariantChoice::custom("(codegen)", custom),
            ],
            block_path: None,
        },
    )
    .unwrap();

    let out_path = _dir.path().join("custom.slx");
    archive.write_to_file(&out_path).unwrap();
    let reparsed = SlxArchive::from_file(&out_path).unwrap();

    let custom_sys = reparsed
        .get_system(&outcome.choice_system_paths[1])
        .unwrap();
    assert!(
        custom_sys
            .blocks
            .iter()
            .any(|b| b.name == "CustomGain" && b.block_type == "Gain")
    );
    assert_eq!(custom_sys.lines.len(), 2);

    // Active choice is (codegen) on the variant block.
    let parent = reparsed.get_system(SYSTEM_PATH).unwrap();
    let variant = parent
        .blocks
        .iter()
        .find(|b| b.properties.get("VariantControlMode").map(|s| s.as_str()) == Some("label"))
        .unwrap();
    assert_eq!(
        variant
            .properties
            .get("LabelModeActiveChoice")
            .map(|s| s.as_str()),
        Some("(codegen)")
    );
}

#[test]
fn vw_003_validation_errors() {
    let (_dir, path) = write_fixture();
    let mut archive = SlxArchive::from_file(&path).unwrap();

    // Empty choices.
    let err = wrap_block_in_variant_subsystem(
        &mut archive,
        &VariantWrap {
            system_path: SYSTEM_PATH.to_string(),
            block_sid: "20".to_string(),
            active_label: "(sim)".to_string(),
            choices: vec![],
            block_path: None,
        },
    );
    assert!(err.is_err());

    // Duplicate labels.
    let err = wrap_block_in_variant_subsystem(
        &mut archive,
        &VariantWrap {
            system_path: SYSTEM_PATH.to_string(),
            block_sid: "20".to_string(),
            active_label: "(sim)".to_string(),
            choices: vec![
                VariantChoice::clone_original("(sim)"),
                VariantChoice::clone_original("(sim)"),
            ],
            block_path: None,
        },
    );
    assert!(err.is_err());

    // active_label not among choices.
    let err = wrap_block_in_variant_subsystem(
        &mut archive,
        &VariantWrap {
            system_path: SYSTEM_PATH.to_string(),
            block_sid: "20".to_string(),
            active_label: "(nope)".to_string(),
            choices: vec![VariantChoice::clone_original("(sim)")],
            block_path: None,
        },
    );
    assert!(err.is_err());

    // Unknown block SID.
    let err = wrap_block_in_variant_subsystem(
        &mut archive,
        &VariantWrap {
            system_path: SYSTEM_PATH.to_string(),
            block_sid: "999".to_string(),
            active_label: "(sim)".to_string(),
            choices: vec![VariantChoice::clone_original("(sim)")],
            block_path: None,
        },
    );
    assert!(err.is_err());

    // Unknown system path.
    let err = wrap_block_in_variant_subsystem(
        &mut archive,
        &VariantWrap {
            system_path: "simulink/systems/system_404.xml".to_string(),
            block_sid: "20".to_string(),
            active_label: "(sim)".to_string(),
            choices: vec![VariantChoice::clone_original("(sim)")],
            block_path: None,
        },
    );
    assert!(err.is_err());
}

#[test]
fn vw_004_new_block_and_new_system_helpers() {
    let sys = new_system();
    assert!(sys.blocks.is_empty() && sys.lines.is_empty() && sys.chart.is_none());

    let b = new_block("Gain", "G", Some("7".into()), 1, 1);
    assert_eq!(b.block_type, "Gain");
    assert_eq!(b.sid.as_deref(), Some("7"));
    let pc = b.port_counts.as_ref().unwrap();
    assert_eq!(pc.ins, Some(1));
    assert_eq!(pc.outs, Some(1));
    assert_eq!(b.ports.len(), 2);
    assert_eq!(b.ports[0].port_type, "in");
    assert_eq!(b.ports[1].port_type, "out");
    assert!(b.properties.contains_key("Position"));

    // Zero-port block.
    let t = new_block("Terminator", "T", None, 0, 0);
    assert!(t.port_counts.is_none());
    assert!(t.ports.is_empty());
    assert!(t.sid.is_none());
}

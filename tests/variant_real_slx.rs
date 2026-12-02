//! Fixture-gated end-to-end test: wrap a real `.slx` MATLAB Function
//! block using the same call pattern KICodegen uses (clone_original +
//! custom CFunction choice + block_path for Stateflow retargeting), then
//! verify the archive round-trips with the expected variant structure.
//!
//! Run with:
//!   KICO_REAL_SLX=/path/to/Test_KiKO.slx cargo test --test variant_real_slx

use rustylink::model::{EndpointRef, Line, Point, SlxArchive, SlxContent};
use rustylink::variant::{
    VariantChoice, VariantWrap, new_block, new_system, wrap_block_in_variant_subsystem,
};

fn codegen_choice() -> rustylink::model::System {
    let mut sys = new_system();
    let mut sid = 100u64;
    let mut next = || {
        let s = sid.to_string();
        sid += 1;
        s
    };
    let mut in_sids = Vec::new();
    for i in 1..=7u32 {
        let s = next();
        let mut b = new_block("Inport", &format!("In{i}"), Some(s.clone()), 0, 1);
        if i > 1 {
            b.properties.insert("Port".into(), i.to_string());
        }
        b.port_counts = None;
        b.ports.clear();
        sys.blocks.push(b);
        in_sids.push(s);
    }
    let cf_sid = next();
    let mut cf = new_block(
        "CFunction",
        "jointTrackingAcceleration",
        Some(cf_sid.clone()),
        7,
        3,
    );
    cf.properties.insert(
        "OutputCode".into(),
        "joint_ik_task_linear_tracking_acceleration(q, dq, q_target, dq_target, ddq_target, lambda_tracking, task_weight, ddq_des, H, f);".into(),
    );
    sys.blocks.push(cf);
    let mut out_sids = Vec::new();
    for j in 1..=3u32 {
        let s = next();
        let mut b = new_block("Outport", &format!("Out{j}"), Some(s.clone()), 1, 0);
        if j > 1 {
            b.properties.insert("Port".into(), j.to_string());
        }
        b.port_counts = None;
        b.ports.clear();
        sys.blocks.push(b);
        out_sids.push(s);
    }
    for (i, isid) in in_sids.iter().enumerate() {
        sys.lines.push(Line {
            name: None,
            zorder: None,
            src: Some(EndpointRef {
                sid: isid.clone(),
                port_type: "out".into(),
                port_index: 1,
            }),
            dst: Some(EndpointRef {
                sid: cf_sid.clone(),
                port_type: "in".into(),
                port_index: (i + 1) as u32,
            }),
            points: vec![
                Point {
                    x: 50,
                    y: 70 + i as i32 * 60,
                },
                Point {
                    x: 130,
                    y: 70 + i as i32 * 60,
                },
            ],
            labels: None,
            branches: Vec::new(),
            properties: Default::default(),
        });
    }
    for (j, osid) in out_sids.iter().enumerate() {
        sys.lines.push(Line {
            name: None,
            zorder: None,
            src: Some(EndpointRef {
                sid: cf_sid.clone(),
                port_type: "out".into(),
                port_index: (j + 1) as u32,
            }),
            dst: Some(EndpointRef {
                sid: osid.clone(),
                port_type: "in".into(),
                port_index: 1,
            }),
            points: vec![
                Point {
                    x: 180,
                    y: 70 + j as i32 * 60,
                },
                Point {
                    x: 230,
                    y: 70 + j as i32 * 60,
                },
            ],
            labels: None,
            branches: Vec::new(),
            properties: Default::default(),
        });
    }
    sys.properties
        .insert("SIDHighWatermark".into(), "200".into());
    sys
}

#[test]
fn vw_real_slx_wrap() {
    let Ok(src) = std::env::var("KICO_REAL_SLX") else {
        eprintln!("skipping: set KICO_REAL_SLX to a pristine .slx fixture");
        return;
    };
    if !std::path::Path::new(&src).exists() {
        eprintln!("skipping: fixture {src} not found");
        return;
    }
    let out = "/tmp/Test_KiKO_rustylink.slx";
    std::fs::copy(&src, out).unwrap();

    let mut archive = SlxArchive::from_file(out).unwrap();
    let outcome = wrap_block_in_variant_subsystem(
        &mut archive,
        &VariantWrap {
            system_path: "simulink/systems/system_12.xml".to_string(),
            block_sid: "26".to_string(),
            active_label: "(sim)".to_string(),
            choices: vec![
                VariantChoice::clone_original("(sim)"),
                VariantChoice::custom("(codegen)", codegen_choice()),
            ],
            block_path: Some(
                "joint_IK_task_INTERFACE/Joint_tracking_objective/jointTrackingAcceleration"
                    .to_string(),
            ),
        },
    )
    .unwrap();
    archive.write_to_file(out).unwrap();
    eprintln!("wrote {out}: {outcome:?}");

    // Re-parse and verify structure.
    let archive = SlxArchive::from_file(out).unwrap();
    let variant_sys = archive
        .get_system(&outcome.variant_system_path)
        .expect("variant system missing");
    let variant_block = variant_sys
        .blocks
        .iter()
        .find(|b| b.properties.get("Variant").map(|s| s.as_str()) == Some("on"))
        .or_else(|| {
            // The variant block lives in the PARENT system; check there.
            archive
                .get_system("simulink/systems/system_12.xml")
                .and_then(|s| {
                    s.blocks
                        .iter()
                        .find(|b| b.properties.get("Variant").map(|v| v.as_str()) == Some("on"))
                })
        })
        .expect("no variant block found");
    assert_eq!(
        variant_block
            .properties
            .get("LabelModeActiveChoice")
            .map(|s| s.as_str()),
        Some("(sim)")
    );

    // Stateflow retarget: machine instance + chart name must point into
    // the (sim) choice.
    let expected = "joint_IK_task_INTERFACE/Joint_tracking_objective/jointTrackingAcceleration/(sim)/jointTrackingAcceleration";
    let mut found = false;
    for e in &archive.entries {
        if e.path.starts_with("simulink/stateflow/") {
            if let SlxContent::Raw(d) = &e.content {
                let t = String::from_utf8_lossy(d);
                if t.contains(expected) {
                    found = true;
                }
                assert!(
                    !t.contains(">joint_IK_task_INTERFACE/Joint_tracking_objective/jointTrackingAcceleration<"),
                    "stale stateflow name in {}",
                    e.path
                );
            }
        }
    }
    assert!(found, "stateflow names not retargeted to {expected}");
}

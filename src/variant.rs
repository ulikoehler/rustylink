//! Construction API for Simulink *variant subsystems* in `.slx` archives.
//!
//! [`wrap_block_in_variant_subsystem`] takes an existing block inside a
//! system and rewrites the archive so that the block lives inside a newly
//! created variant subsystem: the parent system gets a `SubSystem` block
//! carrying `Variant`/`VariantControlMode`/`LabelModeActiveChoice`
//! properties, a new `simulink/systems/system_N.xml` entry describes the
//! variant system's interface (Inport/Outport blocks plus one variant
//! choice `SubSystem` per label), and one `system_M_i.xml` entry per choice
//! holds the choice's implementation.
//!
//! # Layout assumptions
//!
//! No real `.slx` variant-subsystem fixture was available on this machine,
//! so the emitted layout follows the documented Simulink structure and the
//! old-format `.mdl` variant layout found locally
//! (`BlockType SubSystem` + `Variant on` on the parent, choice children
//! carrying `VariantControl`):
//!
//! * The variant parent block is a regular `SubSystem` block with
//!   `<System Ref="system_N"/>` and properties `Variant=on`,
//!   `VariantControlMode=label`, `LabelModeActiveChoice=<active label>`.
//! * The variant system file contains `Inport`/`Outport` blocks (one per
//!   interface port, named after the wrapped block's port names) and one
//!   `SubSystem` choice block per label carrying
//!   `<P Name="VariantControl">label</P>` and `<System Ref="system_M"/>`.
//!   **There are no `Line` elements** — MathWorks documents that blocks
//!   inside a Variant Subsystem have no drawn connections; the software
//!   wires the active variant to the Inport/Outport blocks by port index
//!   during compilation (this also matches `connection_targets`, which
//!   merges variant-child summaries by port index).
//! * Each choice system contains `Inport` blocks → implementation →
//!   `Outport` blocks wired with ordinary `Line` elements.
//! * `VariantStart`/`VariantEnd`/`VariantSink`/`VariantSource` blocks are
//!   *inline* variant blocks and are **not** part of a variant
//!   subsystem's internal layout, so they are not emitted.
//! * Per-system `_rels/system_X.xml.rels` files are created/updated so
//!   that every `<System Ref="…">` in each touched system file has a
//!   matching `Relationship` entry, mirroring real `.slx` packages.
//!
//! SIDs are allocated per system file (matching Simulink semantics) and
//! `SIDHighWatermark` is bumped wherever blocks are added.

use crate::model::*;
use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use std::collections::BTreeSet;

// ────────────────────────────────────────────────────────────────────────────
// Public API
// ────────────────────────────────────────────────────────────────────────────

/// Specification for [`wrap_block_in_variant_subsystem`].
#[derive(Debug, Clone)]
pub struct VariantWrap {
    /// Zip path of the system XML containing the block, e.g.
    /// `"simulink/systems/system_5.xml"`.
    pub system_path: String,
    /// SID of the block to wrap.
    pub block_sid: String,
    /// Label of the active variant choice
    /// (`LabelModeActiveChoice` on the variant block). Must equal one of
    /// the [`VariantChoice::label`] values.
    pub active_label: String,
    /// The variant choices. Order determines the order of choice blocks
    /// inside the variant system.
    pub choices: Vec<VariantChoice>,
    /// MATLAB block path of the wrapped block (e.g.
    /// `"Top/Sub/BlockName"`, model name excluded), as used by Stateflow
    /// machine instances and chart `name` properties. When set and a
    /// [`VariantChoiceContent::CloneOriginal`] choice exists, those names
    /// are rewritten to the clone's new path inside the choice so the
    /// chart keeps resolving. `None` skips the rewrite.
    pub block_path: Option<String>,
}

/// One variant choice inside a [`VariantWrap`].
#[derive(Debug, Clone)]
pub struct VariantChoice {
    /// Variant control label, e.g. `"(sim)"` or `"(codegen)"`. Becomes the
    /// `VariantControl` property of the choice block and the block name.
    pub label: String,
    /// What the choice system contains.
    pub content: VariantChoiceContent,
}

impl VariantChoice {
    /// A choice whose system contains a copy of the wrapped block wired
    /// between fresh Inport/Outport blocks.
    pub fn clone_original(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            content: VariantChoiceContent::CloneOriginal,
        }
    }

    /// A choice whose system is supplied fully built by the caller. The
    /// [`System`] must expose the same number of in/out ports (by index)
    /// as the wrapped block; it is written verbatim as the choice's
    /// `system_M.xml` entry.
    pub fn custom(label: impl Into<String>, system: System) -> Self {
        Self {
            label: label.into(),
            content: VariantChoiceContent::Custom(Box::new(system)),
        }
    }
}

/// Content of a variant choice system.
#[derive(Debug, Clone)]
pub enum VariantChoiceContent {
    /// Inports → a deep copy of the wrapped block → Outports.
    CloneOriginal,
    /// A caller-built [`System`] used verbatim as the choice's system file.
    Custom(Box<System>),
}

/// Result of a successful [`wrap_block_in_variant_subsystem`] call.
#[derive(Debug, Clone)]
pub struct WrapOutcome {
    /// Zip path of the new variant subsystem entry, e.g.
    /// `"simulink/systems/system_7.xml"`.
    pub variant_system_path: String,
    /// SID assigned to the new variant `SubSystem` block in the parent
    /// system (replacing the wrapped block).
    pub variant_block_sid: String,
    /// Zip paths of the newly created choice system entries, in the same
    /// order as [`VariantWrap::choices`].
    pub choice_system_paths: Vec<String>,
}

/// Wrap an existing block in `archive` into a label-mode variant subsystem.
///
/// See the [module documentation](self) for the emitted layout. Returns an
/// error if the system path does not contain a parsed system, the block
/// SID is not found, the choice list is empty, labels are duplicated, or
/// `active_label` does not match a choice label.
pub fn wrap_block_in_variant_subsystem(
    archive: &mut SlxArchive,
    spec: &VariantWrap,
) -> Result<WrapOutcome> {
    // ── Validate spec ────────────────────────────────────────────────────
    if spec.choices.is_empty() {
        bail!("VariantWrap.choices must contain at least one choice");
    }
    let mut seen = BTreeSet::new();
    for c in &spec.choices {
        if !seen.insert(c.label.as_str()) {
            bail!("duplicate variant choice label {:?}", c.label);
        }
    }
    if !spec.choices.iter().any(|c| c.label == spec.active_label) {
        bail!(
            "active_label {:?} does not match any choice label",
            spec.active_label
        );
    }

    // ── Locate the block and snapshot what we need ───────────────────────
    let (block_index, original) = {
        let system = archive
            .get_system(&spec.system_path)
            .with_context(|| format!("no parsed system at {}", spec.system_path))?;
        let idx = system
            .blocks
            .iter()
            .position(|b| b.sid.as_deref() == Some(spec.block_sid.as_str()))
            .ok_or_else(|| {
                anyhow!(
                    "block SID {:?} not found in {}",
                    spec.block_sid,
                    spec.system_path
                )
            })?;
        (idx, system.blocks[idx].clone())
    };

    let (ins, outs) = port_counts(&original);
    let in_names = port_names(&original, "in", ins);
    let out_names = port_names(&original, "out", outs);

    // ── Allocate fresh system_N names ────────────────────────────────────
    // New system files live next to the parent system file so that
    // `<System Ref="system_N"/>` resolves in the same directory.
    let systems_dir = spec
        .system_path
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");
    let join = |name: &str| {
        if systems_dir.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", systems_dir, name)
        }
    };
    // All numeric system_N indices already used in this directory.
    let mut reserved = system_index_set(archive, systems_dir);
    let alloc_index = |reserved: &mut BTreeSet<u64>| -> u64 {
        let mut i = reserved.iter().next_back().map(|m| m + 1).unwrap_or(1);
        while !reserved.insert(i) {
            i += 1;
        }
        i
    };
    let variant_index = alloc_index(&mut reserved);
    let mut choice_indices = Vec::with_capacity(spec.choices.len());
    for _ in &spec.choices {
        choice_indices.push(alloc_index(&mut reserved));
    }
    let variant_system_name = format!("system_{}", variant_index);
    let variant_system_path = join(&format!("{}.xml", variant_system_name));
    let choice_system_paths: Vec<String> = choice_indices
        .iter()
        .map(|i| join(&format!("system_{}.xml", i)))
        .collect();

    // ── Build the new system files ───────────────────────────────────────
    // Simulink requires SIDs to be unique across the whole model — the
    // variant container, every choice system, AND the variant block that
    // replaces the wrapped block in the parent file all draw from one
    // archive-global counter seeded above the highest SID in use.
    let mut variant_alloc = {
        let floor = archive_max_sid(archive);
        let mut alloc = SidAlloc {
            next: floor + 1,
            max_used: floor,
        };
        let mut raise = |sid: &str| {
            if let Some(n) = sid_number(sid) {
                alloc.max_used = alloc.max_used.max(n);
            }
        };
        visit_block_sids(&original, &mut raise);
        for choice in &spec.choices {
            if let VariantChoiceContent::Custom(sys) = &choice.content {
                for b in &sys.blocks {
                    visit_block_sids(b, &mut raise);
                }
            }
        }
        alloc.next = alloc.max_used + 1;
        alloc
    };

    let mut new_systems: Vec<(String, System)> = Vec::new();
    for (choice, path) in spec.choices.iter().zip(choice_system_paths.iter()) {
        let content = match &choice.content {
            VariantChoiceContent::CloneOriginal => build_clone_choice_system(
                &original,
                ins,
                outs,
                &in_names,
                &out_names,
                &mut variant_alloc,
            ),
            VariantChoiceContent::Custom(sys) => {
                let mut sys = sys.as_ref().clone();
                renumber_system_sids(&mut sys, &mut variant_alloc);
                sys
            }
        };
        new_systems.push((path.clone(), content));
    }

    let (variant_system, choice_names) = build_variant_system(
        &original,
        ins,
        outs,
        &in_names,
        &out_names,
        spec,
        &choice_system_paths,
        &mut variant_alloc,
    );

    // ── Mutate the parent system: swap block, rewire lines ───────────────
    let variant_sid;
    {
        let system = archive.get_system_mut(&spec.system_path).unwrap();
        let old_sid = spec.block_sid.clone();

        // The variant block's SID comes from the same archive-global
        // counter as the new system files — SIDs must be unique across
        // the whole model, not just within one system file.
        variant_sid = variant_alloc.next();
        let mut parent_alloc = SidAlloc::from_system(system);
        parent_alloc.max_used = parent_alloc
            .max_used
            .max(variant_sid.trim().parse::<u64>().unwrap_or(0));
        ensure_watermark(system, parent_alloc.max_used());

        // Replace the wrapped block with the variant SubSystem block.
        let variant_block = build_variant_block(
            &original,
            &variant_sid,
            &spec.active_label,
            &variant_system_name,
        );
        system.blocks[block_index] = variant_block;

        // Re-point every line endpoint that referenced the old block.
        for line in &mut system.lines {
            rewire_line(line, &old_sid, &variant_sid);
        }
    }

    // ── Append the new entries ───────────────────────────────────────────
    for (path, system) in new_systems {
        archive.entries.push(SlxArchiveEntry {
            path,
            content: SlxContent::SystemXml(Box::new(system)),
            compressed: true,
        });
    }
    archive.entries.push(SlxArchiveEntry {
        path: variant_system_path.clone(),
        content: SlxContent::SystemXml(Box::new(variant_system)),
        compressed: true,
    });

    // ── Fix up per-system .rels files for <System Ref="…"> targets ───────
    ensure_system_rels(archive, &spec.system_path);
    ensure_system_rels(archive, &variant_system_path);
    for path in &choice_system_paths {
        ensure_system_rels(archive, path);
    }

    // ── Retarget Stateflow machine/chart names into the clone choice ────
    // A MATLAB Function's Stateflow machine instance and chart `name`
    // properties hold the block's MATLAB path. The clone moves the chart
    // block to `<old_path>/<choice>/<block name>`; without rewriting those
    // names Simulink reports the chart block as corrupted.
    if let Some(old_path) = spec.block_path.as_deref()
        && let Some(j) = spec
            .choices
            .iter()
            .position(|c| matches!(c.content, VariantChoiceContent::CloneOriginal))
    {
        let new_path = format!("{}/{}/{}", old_path, choice_names[j], original.name);
        retarget_stateflow_names(archive, old_path, &new_path);
    }

    Ok(WrapOutcome {
        variant_system_path,
        variant_block_sid: variant_sid,
        choice_system_paths,
    })
}

// ────────────────────────────────────────────────────────────────────────────
// Small public constructors (usable without the `egui` feature)
// ────────────────────────────────────────────────────────────────────────────

/// Create an empty [`System`] (no properties, blocks, lines, annotations,
/// or chart). Useful as a starting point for [`VariantChoice::custom`]
/// content or any programmatically built model.
pub fn new_system() -> System {
    System {
        properties: IndexMap::new(),
        blocks: Vec::new(),
        lines: Vec::new(),
        annotations: Vec::new(),
        chart: None,
    }
}

/// Create a [`Block`] with the given type, name, optional SID and port
/// counts. Mirrors what the (egui-only) `create_default_block` produces:
/// a `Position`/`PortCounts`/`PortProperties` skeleton with 1-based port
/// indices. The position defaults to `"[0, 0, 30, 30]"` — adjust
/// `block.position`/`properties["Position"]` as needed.
pub fn new_block(block_type: &str, name: &str, sid: Option<String>, ins: u32, outs: u32) -> Block {
    let pos = "[0, 0, 30, 30]".to_string();
    let mut properties = IndexMap::new();
    properties.insert("Position".to_string(), pos.clone());

    let port_counts = if ins > 0 || outs > 0 {
        Some(PortCounts {
            ins: (ins > 0).then_some(ins),
            outs: (outs > 0).then_some(outs),
            ..Default::default()
        })
    } else {
        None
    };

    let mut ports = Vec::new();
    for i in 1..=ins {
        ports.push(Port {
            port_type: "in".to_string(),
            index: Some(i),
            properties: IndexMap::new(),
        });
    }
    for i in 1..=outs {
        ports.push(Port {
            port_type: "out".to_string(),
            index: Some(i),
            properties: IndexMap::new(),
        });
    }

    Block {
        block_type: block_type.to_string(),
        name: name.to_string(),
        sid,
        tag_name: "Block".to_string(),
        position: Some(pos),
        zorder: None,
        commented: false,
        name_location: NameLocation::Bottom,
        is_matlab_function: crate::simulink_libraries::traits::block_traits(block_type)
            .stateflow_backed,
        value: None,
        value_kind: ValueKind::Unknown,
        value_rows: None,
        value_cols: None,
        properties,
        ref_properties: BTreeSet::new(),
        port_counts,
        ports,
        subsystem: None,
        system_ref: None,
        c_function: None,
        instance_data: None,
        link_data: None,
        mask: None,
        annotations: Vec::new(),
        background_color: None,
        show_name: None,
        font_size: None,
        font_weight: None,
        mask_display_text: None,
        current_setting: None,
        block_mirror: None,
        library_source: None,
        library_block_path: None,
        library_missing: false,
        dashboard_binding: None,
        child_order: Vec::new(),
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Internals
// ────────────────────────────────────────────────────────────────────────────

/// Effective `(ins, outs)` port counts of a block, falling back to counting
/// `ports` entries when `PortCounts` is absent.
fn port_counts(block: &Block) -> (u32, u32) {
    let count = |t: &str| {
        block
            .ports
            .iter()
            .filter(|p| p.port_type == t)
            .filter_map(|p| p.index)
            .max()
            .unwrap_or(0)
    };
    let ins = block
        .port_counts
        .as_ref()
        .and_then(|pc| pc.ins)
        .unwrap_or_else(|| count("in"));
    let outs = block
        .port_counts
        .as_ref()
        .and_then(|pc| pc.outs)
        .unwrap_or_else(|| count("out"));
    (ins, outs)
}

/// Interface port names for in/out port `i` (1-based): the port's `Name`
/// property when present, else `"In{i}"`/`"Out{i}"`.
fn port_names(block: &Block, port_type: &str, count: u32) -> Vec<String> {
    (1..=count)
        .map(|i| {
            block
                .ports
                .iter()
                .find(|p| p.port_type == port_type && p.index == Some(i))
                .and_then(|p| p.properties.get("Name"))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{}{}", if port_type == "in" { "In" } else { "Out" }, i))
        })
        .collect()
}

/// Port properties of `block`'s `port_type` port `i` (for copying onto
/// generated Inport/Outport port elements).
fn port_props(block: &Block, port_type: &str, index: u32) -> IndexMap<String, String> {
    block
        .ports
        .iter()
        .find(|p| p.port_type == port_type && p.index == Some(index))
        .map(|p| p.properties.clone())
        .unwrap_or_default()
}

/// All numeric `system_N` indices used by entry paths directly inside
/// `dir`. Index allocation is per directory so `<System Ref>` resolution
/// (which is relative to the referencing file's directory) stays correct.
fn system_index_set(archive: &SlxArchive, dir: &str) -> BTreeSet<u64> {
    let mut set = BTreeSet::new();
    for path in archive.entry_paths() {
        let parent = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        if parent != dir {
            continue;
        }
        if let Some(stem) = path
            .rsplit('/')
            .next()
            .and_then(|f| f.strip_prefix("system_"))
            .and_then(|f| f.strip_suffix(".xml"))
            .and_then(|s| s.parse::<u64>().ok())
        {
            set.insert(stem);
        }
    }
    set
}

/// Highest numeric SID used by any block in any parsed system entry of
/// the archive. Simulink allocates SIDs from a model-wide counter, so new
/// blocks must continue that sequence to avoid "conflicting identifiers"
/// warnings.
fn archive_max_sid(archive: &SlxArchive) -> u64 {
    let mut max = 0u64;
    let mut visit = |sid: &str| {
        if let Some(n) = sid_number(sid) {
            max = max.max(n);
        }
    };
    for entry in &archive.entries {
        if let SlxContent::SystemXml(system) = &entry.content {
            for b in &system.blocks {
                visit_block_sids(b, &mut visit);
            }
        }
    }
    max
}

/// Numeric value of a SID, tolerating composite `"base::sub"` forms by
/// taking the part before `::`.
fn sid_number(sid: &str) -> Option<u64> {
    sid.split("::").next()?.trim().parse::<u64>().ok()
}

/// Per-system-file SID allocator. SIDs only need to be unique within one
/// `system_*.xml` file.
struct SidAlloc {
    next: u64,
    max_used: u64,
}

impl SidAlloc {
    fn from_system(system: &System) -> Self {
        let mut max = system
            .properties
            .get("SIDHighWatermark")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let mut visit = |sid: &str| {
            if let Ok(n) = sid.trim().parse::<u64>() {
                max = max.max(n);
            }
        };
        for b in &system.blocks {
            visit_block_sids(b, &mut visit);
        }
        Self {
            next: max + 1,
            max_used: max,
        }
    }

    fn next(&mut self) -> String {
        let sid = self.next.to_string();
        self.next += 1;
        self.max_used = self.max_used.max(self.next - 1);
        sid
    }

    fn max_used(&self) -> u64 {
        self.max_used
    }
}

fn visit_block_sids(block: &Block, visit: &mut impl FnMut(&str)) {
    if let Some(sid) = &block.sid {
        visit(sid);
    }
    for ann in &block.annotations {
        if let Some(sid) = &ann.sid {
            visit(sid);
        }
    }
    if let Some(sub) = &block.subsystem {
        for b in &sub.blocks {
            visit_block_sids(b, visit);
        }
        for ann in &sub.annotations {
            if let Some(sid) = &ann.sid {
                visit(sid);
            }
        }
    }
}

/// Raise `SIDHighWatermark` so it covers `used` (no-op when already higher
/// or when the property is absent — matching the "bump if present"
/// convention; callers building fresh systems set it explicitly).
fn ensure_watermark(system: &mut System, used: u64) {
    if !system.properties.contains_key("SIDHighWatermark") {
        return;
    }
    let cur = system
        .properties
        .get("SIDHighWatermark")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if used > cur {
        system
            .properties
            .insert("SIDHighWatermark".to_string(), used.to_string());
    }
}

/// Force `SIDHighWatermark` to at least `used`, inserting the property when
/// absent (used for newly created system files).
fn set_watermark(system: &mut System, used: u64) {
    let cur = system
        .properties
        .get("SIDHighWatermark")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if used > cur || !system.properties.contains_key("SIDHighWatermark") {
        system
            .properties
            .insert("SIDHighWatermark".to_string(), used.to_string());
    }
}

/// Properties copied verbatim from the wrapped block onto the variant
/// block (display/annotation-level settings that remain meaningful on a
/// SubSystem).
const COPIED_BLOCK_PROPS: &[&str] = &[
    "ShowName",
    "BackgroundColor",
    "FontName",
    "FontSize",
    "FontWeight",
    "DropShadow",
    "Commented",
];

/// Build the variant `SubSystem` block that replaces the wrapped block in
/// the parent system.
fn build_variant_block(original: &Block, sid: &str, active_label: &str, system_ref: &str) -> Block {
    let mut properties = IndexMap::new();
    // Position/ZOrder first, matching the conventional property order.
    if let Some(pos) = &original.position {
        properties.insert("Position".to_string(), pos.clone());
    } else if let Some(pos) = original.properties.get("Position") {
        properties.insert("Position".to_string(), pos.clone());
    }
    if let Some(z) = &original.zorder {
        properties.insert("ZOrder".to_string(), z.clone());
    } else if let Some(z) = original.properties.get("ZOrder") {
        properties.insert("ZOrder".to_string(), z.clone());
    }
    for key in COPIED_BLOCK_PROPS {
        if let Some(v) = original.properties.get(*key) {
            properties.insert((*key).to_string(), v.clone());
        }
    }
    // Conventional SubSystem properties (as seen on real .slx/.mdl files).
    properties.insert("TreatAsAtomicUnit".to_string(), "on".to_string());
    properties.insert("ContentPreviewEnabled".to_string(), "on".to_string());
    // Variant-subsystem markers.
    properties.insert("Variant".to_string(), "on".to_string());
    properties.insert("VariantControlMode".to_string(), "label".to_string());
    properties.insert(
        "LabelModeActiveChoice".to_string(),
        active_label.to_string(),
    );

    let mut block = Block {
        block_type: "SubSystem".to_string(),
        name: original.name.clone(),
        sid: Some(sid.to_string()),
        tag_name: "Block".to_string(),
        position: original.position.clone(),
        zorder: original.zorder.clone(),
        commented: original.commented,
        name_location: original.name_location,
        is_matlab_function: false,
        value: None,
        value_kind: ValueKind::Unknown,
        value_rows: None,
        value_cols: None,
        properties,
        ref_properties: BTreeSet::new(),
        port_counts: original.port_counts.clone(),
        ports: original.ports.clone(),
        subsystem: None,
        system_ref: Some(system_ref.to_string()),
        c_function: None,
        instance_data: None,
        link_data: None,
        mask: None,
        annotations: Vec::new(),
        background_color: original.background_color.clone(),
        show_name: original.show_name,
        font_size: original.font_size,
        font_weight: original.font_weight.clone(),
        mask_display_text: None,
        current_setting: None,
        block_mirror: original.block_mirror,
        library_source: None,
        library_block_path: None,
        library_missing: false,
        dashboard_binding: None,
        child_order: Vec::new(),
    };
    // Ensure Position property exists even when the original lacked one.
    if !block.properties.contains_key("Position")
        && let Some(pos) = &block.position
    {
        block.properties.insert("Position".to_string(), pos.clone());
    }
    block
}

/// Build the variant-system `System` (the `system_N.xml` referenced by the
/// variant block): Inports, choice SubSystems, Outports — no lines.
/// Returns the system plus the emitted choice block names (needed to
/// compute cloned block paths for Stateflow retargeting).
#[allow(clippy::too_many_arguments)]
fn build_variant_system(
    original: &Block,
    ins: u32,
    outs: u32,
    in_names: &[String],
    out_names: &[String],
    spec: &VariantWrap,
    choice_system_paths: &[String],
    alloc: &mut SidAlloc,
) -> (System, Vec<String>) {
    let mut system = new_system();
    let mut z = 0i64;
    let mut used_names: BTreeSet<String> = BTreeSet::new();

    // Inports (left column).
    for i in 1..=ins {
        let name = unique_name(&in_names[(i - 1) as usize], &mut used_names);
        let sid = alloc.next();
        let y = 40 + (i as i64 - 1) * 30;
        let mut b = interface_port_block(
            "Inport",
            &name,
            &sid,
            i,
            &format!("[30, {}, 60, {}]", y, y + 14),
            port_props(original, "in", i),
        );
        b.zorder = Some(z.to_string());
        b.properties.insert("ZOrder".to_string(), z.to_string());
        z -= 1;
        system.blocks.push(b);
    }

    // Variant choice SubSystems (middle column), one per label.
    let mut choice_names = Vec::with_capacity(spec.choices.len());
    for (j, choice) in spec.choices.iter().enumerate() {
        let choice_ref = choice_system_paths[j]
            .rsplit('/')
            .next()
            .unwrap_or(&choice_system_paths[j])
            .trim_end_matches(".xml")
            .to_string();
        let name = unique_name(&choice.label, &mut used_names);
        choice_names.push(name.clone());
        let sid = alloc.next();
        let y = 40 + (j as i64) * 60;
        let mut properties = IndexMap::new();
        properties.insert(
            "Position".to_string(),
            format!("[160, {}, 280, {}]", y, y + 50),
        );
        properties.insert("ZOrder".to_string(), z.to_string());
        properties.insert("TreatAsAtomicUnit".to_string(), "on".to_string());
        properties.insert("VariantControl".to_string(), choice.label.clone());
        let mut b = Block {
            block_type: "SubSystem".to_string(),
            name,
            sid: Some(sid),
            tag_name: "Block".to_string(),
            position: Some(format!("[160, {}, 280, {}]", y, y + 50)),
            zorder: Some(z.to_string()),
            commented: false,
            name_location: NameLocation::Bottom,
            is_matlab_function: false,
            value: None,
            value_kind: ValueKind::Unknown,
            value_rows: None,
            value_cols: None,
            properties,
            ref_properties: BTreeSet::new(),
            port_counts: original.port_counts.clone(),
            ports: original.ports.clone(),
            subsystem: None,
            system_ref: Some(choice_ref),
            c_function: None,
            instance_data: None,
            link_data: None,
            mask: None,
            annotations: Vec::new(),
            background_color: None,
            show_name: None,
            font_size: None,
            font_weight: None,
            mask_display_text: None,
            current_setting: None,
            block_mirror: None,
            library_source: None,
            library_block_path: None,
            library_missing: false,
            dashboard_binding: None,
            child_order: Vec::new(),
        };
        // Fall back to explicit ins/outs when the original had no
        // PortCounts element.
        if b.port_counts.is_none() && (ins > 0 || outs > 0) {
            b.port_counts = Some(PortCounts {
                ins: (ins > 0).then_some(ins),
                outs: (outs > 0).then_some(outs),
                ..Default::default()
            });
        }
        z -= 1;
        system.blocks.push(b);
    }

    // Outports (right column).
    for k in 1..=outs {
        let name = unique_name(&out_names[(k - 1) as usize], &mut used_names);
        let sid = alloc.next();
        let y = 40 + (k as i64 - 1) * 30;
        let mut b = interface_port_block(
            "Outport",
            &name,
            &sid,
            k,
            &format!("[380, {}, 410, {}]", y, y + 14),
            port_props(original, "out", k),
        );
        b.zorder = Some(z.to_string());
        b.properties.insert("ZOrder".to_string(), z.to_string());
        z -= 1;
        system.blocks.push(b);
    }

    set_watermark(&mut system, alloc.max_used());
    (system, choice_names)
}

/// Build an `Inport`/`Outport` block. `index` is the 1-based interface port
/// number (emitted as `<P Name="Port">` for index > 1).
fn interface_port_block(
    block_type: &str,
    name: &str,
    sid: &str,
    index: u32,
    position: &str,
    port_properties: IndexMap<String, String>,
) -> Block {
    let port_type = if block_type == "Inport" { "out" } else { "in" };
    let mut properties = IndexMap::new();
    properties.insert("Position".to_string(), position.to_string());
    if index > 1 {
        properties.insert("Port".to_string(), index.to_string());
    }
    // Outport blocks carry no PortProperties in Simulink output — signal
    // names/PropagatedSignals only exist on output ports, and an Outport's
    // single port is an input. Inports keep theirs (their port is an
    // output, matching the model's existing convention).
    let ports = if block_type == "Outport" {
        Vec::new()
    } else {
        vec![Port {
            port_type: port_type.to_string(),
            index: Some(1),
            properties: port_properties,
        }]
    };
    Block {
        block_type: block_type.to_string(),
        name: name.to_string(),
        sid: Some(sid.to_string()),
        tag_name: "Block".to_string(),
        position: Some(position.to_string()),
        zorder: None,
        commented: false,
        name_location: NameLocation::Bottom,
        is_matlab_function: false,
        value: None,
        value_kind: ValueKind::Unknown,
        value_rows: None,
        value_cols: None,
        properties,
        ref_properties: BTreeSet::new(),
        port_counts: None,
        ports,
        subsystem: None,
        system_ref: None,
        c_function: None,
        instance_data: None,
        link_data: None,
        mask: None,
        annotations: Vec::new(),
        background_color: None,
        show_name: None,
        font_size: None,
        font_weight: None,
        mask_display_text: None,
        current_setting: None,
        block_mirror: None,
        library_source: None,
        library_block_path: None,
        library_missing: false,
        dashboard_binding: None,
        child_order: Vec::new(),
    }
}

/// Build a choice system for `CloneOriginal`: Inports → copy of the
/// wrapped block → Outports, wired with `Line` elements.
fn build_clone_choice_system(
    original: &Block,
    ins: u32,
    outs: u32,
    in_names: &[String],
    out_names: &[String],
    alloc: &mut SidAlloc,
) -> System {
    let mut system = new_system();

    // The cloned block keeps its original SID; generated Inport/Outport
    // SIDs come from the shared variant-scope allocator so they cannot
    // collide with the container or sibling choice systems.

    // Clone of the wrapped block, recentered on the choice canvas. It is
    // pushed between the Inports and Outports below.
    let mut clone = original.clone();
    shift_block_position(&mut clone, 180, 40);
    if clone.sid.is_none() {
        clone.sid = Some(alloc.next());
    }
    let clone_sid = clone.sid.clone().unwrap_or_default();

    // Inports (left of the clone). The clone's own name is reserved so an
    // interface port cannot collide with it.
    let mut inport_sids = Vec::with_capacity(ins as usize);
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    used_names.insert(clone.name.clone());
    for i in 1..=ins {
        let name = unique_name(&in_names[(i - 1) as usize], &mut used_names);
        let sid = alloc.next();
        let y = 40 + (i as i64 - 1) * 30;
        let mut b = interface_port_block(
            "Inport",
            &name,
            &sid,
            i,
            &format!("[30, {}, 60, {}]", y, y + 14),
            port_props(original, "in", i),
        );
        b.zorder = Some((-(i as i64)).to_string());
        b.properties
            .insert("ZOrder".to_string(), (-(i as i64)).to_string());
        inport_sids.push(sid);
        system.blocks.push(b);
    }

    system.blocks.push(clone);

    // Outports (right of the clone).
    let mut outport_sids = Vec::with_capacity(outs as usize);
    for k in 1..=outs {
        let name = unique_name(&out_names[(k - 1) as usize], &mut used_names);
        let sid = alloc.next();
        let y = 40 + (k as i64 - 1) * 30;
        let mut b = interface_port_block(
            "Outport",
            &name,
            &sid,
            k,
            &format!("[400, {}, 430, {}]", y, y + 14),
            port_props(original, "out", k),
        );
        b.zorder = Some((-(ins as i64) - (k as i64)).to_string());
        b.properties.insert(
            "ZOrder".to_string(),
            (-(ins as i64) - (k as i64)).to_string(),
        );
        outport_sids.push(sid);
        system.blocks.push(b);
    }

    // Lines: Inport_j → clone.in:j ; clone.out:k → Outport_k.
    let mut z = 1i64;
    for (j, sid) in inport_sids.iter().enumerate() {
        let port_index = (j + 1) as u32;
        system.lines.push(make_line(
            z,
            EndpointRef {
                sid: sid.clone(),
                port_type: "out".to_string(),
                port_index: 1,
            },
            EndpointRef {
                sid: clone_sid.clone(),
                port_type: "in".to_string(),
                port_index,
            },
        ));
        z += 1;
    }
    for (k, sid) in outport_sids.iter().enumerate() {
        let port_index = (k + 1) as u32;
        system.lines.push(make_line(
            z,
            EndpointRef {
                sid: clone_sid.clone(),
                port_type: "out".to_string(),
                port_index,
            },
            EndpointRef {
                sid: sid.clone(),
                port_type: "in".to_string(),
                port_index: 1,
            },
        ));
        z += 1;
    }

    set_watermark(&mut system, alloc.max_used);
    system
}

/// Build a `Line` with both typed fields and the `Src`/`Dst`/`ZOrder`
/// `properties` entries populated (the writer prefers `properties` when
/// present, so both must agree).
fn make_line(zorder: i64, src: EndpointRef, dst: EndpointRef) -> Line {
    let mut properties = IndexMap::new();
    properties.insert("ZOrder".to_string(), zorder.to_string());
    properties.insert("Src".to_string(), endpoint_string(&src));
    properties.insert("Dst".to_string(), endpoint_string(&dst));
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

fn endpoint_string(ep: &EndpointRef) -> String {
    format!("{}#{}:{}", ep.sid, ep.port_type, ep.port_index)
}

/// Re-point every endpoint (line source/destination, including nested
/// branches) that references `old_sid` to `new_sid`, keeping the typed
/// fields and the raw `Src`/`Dst` properties in sync.
fn rewire_line(line: &mut Line, old_sid: &str, new_sid: &str) {
    if let Some(ep) = line.src.as_mut()
        && ep.sid == old_sid
    {
        ep.sid = new_sid.to_string();
    }
    if let Some(ep) = line.dst.as_mut()
        && ep.sid == old_sid
    {
        ep.sid = new_sid.to_string();
    }
    if line.properties.contains_key("Src")
        && let Some(ep) = &line.src
    {
        line.properties
            .insert("Src".to_string(), endpoint_string(ep));
    }
    if line.properties.contains_key("Dst")
        && let Some(ep) = &line.dst
    {
        line.properties
            .insert("Dst".to_string(), endpoint_string(ep));
    }
    for branch in &mut line.branches {
        rewire_branch(branch, old_sid, new_sid);
    }
}

fn rewire_branch(branch: &mut Branch, old_sid: &str, new_sid: &str) {
    if let Some(ep) = branch.dst.as_mut()
        && ep.sid == old_sid
    {
        ep.sid = new_sid.to_string();
    }
    if branch.properties.contains_key("Dst")
        && let Some(ep) = &branch.dst
    {
        branch
            .properties
            .insert("Dst".to_string(), endpoint_string(ep));
    }
    for sub in &mut branch.branches {
        rewire_branch(sub, old_sid, new_sid);
    }
}

/// Translate a block's `Position` so its top-left corner lands at
/// `(left, top)`. No-op when the block has no parseable position.
fn shift_block_position(block: &mut Block, left: i32, top: i32) {
    let pos = block
        .position
        .clone()
        .or_else(|| block.properties.get("Position").cloned());
    let Some(pos) = pos else { return };
    let inner = pos.trim().trim_start_matches('[').trim_end_matches(']');
    let nums: Vec<i32> = inner
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    if nums.len() != 4 {
        return;
    }
    let (l, t, r, b) = (nums[0], nums[1], nums[2], nums[3]);
    let new_pos = format!("[{}, {}, {}, {}]", left, top, r + (left - l), b + (top - t));
    block.position = Some(new_pos.clone());
    block.properties.insert("Position".to_string(), new_pos);
}

/// Ensure `name` is unique within `used_names`, appending `_<n>` on
/// collision.
fn unique_name(name: &str, used: &mut BTreeSet<String>) -> String {
    let base = if name.trim().is_empty() {
        "Variant".to_string()
    } else {
        name.to_string()
    };
    if used.insert(base.clone()) {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{}_{}", base, n);
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

// ────────────────────────────────────────────────────────────────────────────
// .rels maintenance
// ────────────────────────────────────────────────────────────────────────────

/// Collect every `<System Ref="…">` target referenced by blocks in `system`
/// (recursing into inline subsystems).
fn collect_system_refs(system: &System, out: &mut BTreeSet<String>) {
    for block in &system.blocks {
        if let Some(r) = &block.system_ref {
            out.insert(r.clone());
        }
        if let Some(sub) = &block.subsystem {
            collect_system_refs(sub, out);
        }
    }
}

/// `simulink/systems/system_X.xml` →
/// `simulink/systems/_rels/system_X.xml.rels`.
fn system_rels_path(system_path: &str) -> Option<String> {
    let (dir, file) = system_path.rsplit_once('/')?;
    Some(format!("{}/_rels/{}.rels", dir, file))
}

/// Ensure the `_rels` file belonging to `system_path` contains a
/// `Relationship` for every `<System Ref>` used inside that system file.
/// Creates the `.rels` entry when missing; merges into an existing raw
/// entry otherwise. Systems without references are left untouched.
fn ensure_system_rels(archive: &mut SlxArchive, system_path: &str) {
    let refs = {
        let Some(system) = archive.get_system(system_path) else {
            return;
        };
        let mut refs = BTreeSet::new();
        collect_system_refs(system, &mut refs);
        refs
    };
    if refs.is_empty() {
        return;
    }
    let Some(rels_path) = system_rels_path(system_path) else {
        return;
    };

    // Load existing rels text (if any) and determine which Ids are present.
    let mut xml = archive
        .entries
        .iter()
        .find(|e| e.path == rels_path)
        .and_then(|e| match &e.content {
            SlxContent::Raw(data) => String::from_utf8(data.clone()).ok(),
            _ => None,
        })
        .unwrap_or_else(|| {
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\" ?>\n\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n"
                .to_string()
        });
    let has_close = xml.contains("</Relationships>");

    let mut added = false;
    for r in &refs {
        let id_marker = format!("Id=\"{}\"", r);
        if xml.contains(&id_marker) {
            continue;
        }
        let target = if r.ends_with(".xml") {
            r.clone()
        } else {
            format!("{}.xml", r)
        };
        let rel = format!(
            "  <Relationship Id=\"{}\" Target=\"{}\" Type=\"http://schemas.mathworks.com/simulink/2010/relationships/system\"/>\n",
            r, target
        );
        if has_close {
            if let Some(pos) = xml.rfind("</Relationships>") {
                xml.insert_str(pos, &rel);
            }
        } else {
            xml.push_str(&rel);
        }
        added = true;
    }
    if !added && has_close {
        return; // nothing changed
    }
    if !has_close {
        xml.push_str("</Relationships>\n");
    }

    let bytes = xml.into_bytes();
    if let Some(entry) = archive.entries.iter_mut().find(|e| e.path == rels_path) {
        if matches!(entry.content, SlxContent::Raw(_)) {
            entry.content = SlxContent::Raw(bytes);
        }
    } else {
        archive.entries.push(SlxArchiveEntry {
            path: rels_path,
            content: SlxContent::Raw(bytes),
            compressed: true,
        });
    }
}

/// Re-assign every SID inside a caller-built choice `system` from the
/// shared variant-scope allocator and rewrite all in-system references
/// (line endpoints, nested inline subsystems, annotation SIDs). Custom
/// systems arrive with caller-chosen SIDs that can collide with the
/// container or sibling choices — Simulink treats the whole variant
/// scope as one identifier namespace.
fn renumber_system_sids(system: &mut System, alloc: &mut SidAlloc) {
    // Block SIDs are reassigned first (top level, then nested inline
    // systems); lines are rewritten afterwards once every old→new
    // assignment is known.
    let mut sid_map = std::collections::HashMap::new();
    fn collect_block_sids(
        block: &mut Block,
        alloc: &mut SidAlloc,
        map: &mut std::collections::HashMap<String, String>,
    ) {
        if let Some(sid) = block.sid.take() {
            let fresh = alloc.next();
            map.insert(sid.clone(), fresh.clone());
            block.sid = Some(fresh);
        }
        for ann in &mut block.annotations {
            if let Some(sid) = ann.sid.take() {
                let fresh = alloc.next();
                map.insert(sid.clone(), fresh.clone());
                ann.sid = Some(fresh);
            }
        }
        if let Some(sub) = &mut block.subsystem {
            renumber_system_sids_inner(sub, alloc, map);
        }
    }
    fn renumber_system_sids_inner(
        system: &mut System,
        alloc: &mut SidAlloc,
        map: &mut std::collections::HashMap<String, String>,
    ) {
        for b in &mut system.blocks {
            collect_block_sids(b, alloc, map);
        }
        remap_lines(&mut system.lines, map);
    }
    fn remap_endpoint(
        ep: &mut Option<EndpointRef>,
        map: &std::collections::HashMap<String, String>,
    ) {
        if let Some(ep) = ep
            && let Some(new) = map.get(&ep.sid)
        {
            ep.sid = new.clone();
        }
    }
    fn remap_branch(br: &mut Branch, map: &std::collections::HashMap<String, String>) {
        remap_endpoint(&mut br.dst, map);
        for sub in &mut br.branches {
            remap_branch(sub, map);
        }
    }
    fn remap_prop_sid(
        props: &mut IndexMap<String, String>,
        key: &str,
        map: &std::collections::HashMap<String, String>,
    ) {
        if let Some(val) = props.get(key).cloned()
            && let Some((sid, rest)) = val.split_once('#')
            && let Some(new) = map.get(sid)
        {
            props.insert(key.to_string(), format!("{}#{}", new, rest));
        }
    }
    fn remap_lines(lines: &mut [Line], map: &std::collections::HashMap<String, String>) {
        for line in lines {
            // Line.properties may carry Src/Dst strings — the writer
            // prefers properties when present, so rewrite them too.
            remap_prop_sid(&mut line.properties, "Src", map);
            remap_prop_sid(&mut line.properties, "Dst", map);
            remap_endpoint(&mut line.src, map);
            remap_endpoint(&mut line.dst, map);
            for br in &mut line.branches {
                remap_branch(br, map);
            }
        }
    }

    // Pass 1: reassign block SIDs (top level, then nested inline systems).
    for b in &mut system.blocks {
        collect_block_sids(b, alloc, &mut sid_map);
    }
    // Nested inline subsystem lines were already remapped inside
    // renumber_system_sids_inner; remap this level's lines now.
    remap_lines(&mut system.lines, &sid_map);
}

/// Rewrite Stateflow `name` properties (machine instances and charts)
/// that referenced the wrapped block's old MATLAB path so they point at
/// the cloned block inside the `(sim)`-style choice instead. Operates on
/// the raw `simulink/stateflow/*.xml` entries — chart XML is not part of
/// the parsed [`System`] model.
fn retarget_stateflow_names(archive: &mut SlxArchive, old_path: &str, new_path: &str) {
    let prefix_old = format!("{}/", old_path);
    let prefix_new = format!("{}/", new_path);
    let exact_old = format!(">{old_path}<");
    let exact_new = format!(">{new_path}<");
    for entry in &mut archive.entries {
        if !entry.path.starts_with("simulink/stateflow/") {
            continue;
        }
        let SlxContent::Raw(data) = &entry.content else {
            continue;
        };
        let Ok(text) = String::from_utf8(data.clone()) else {
            continue;
        };
        // Prefix rewrite first: `old/…` → `new/…` covers charts nested
        // deeper inside the cloned subtree. `replace` is single-pass so
        // the `old/` prefix inside `new/` itself is not re-scanned.
        let text = text.replace(&prefix_old, &prefix_new);
        // Exact rewrite second: `>old<` → `>new<` covers the wrapped
        // block's own chart/instance name. After the prefix pass every
        // remaining `old` is either this exact value or a different
        // block's path that merely shares the prefix without `/`.
        let text = text.replace(&exact_old, &exact_new);
        if text.as_bytes() != data.as_slice() {
            entry.content = SlxContent::Raw(text.into_bytes());
        }
    }
}

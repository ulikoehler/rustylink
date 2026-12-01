//! Simulink System XML parser.
//!
//! Provides [`SimulinkParser`] to load and parse Simulink XML system descriptions
//! into strongly-typed Rust structures. Sub-modules split the parser into focused
//! areas:
//!
//! - [`source`] – File I/O abstraction (filesystem vs. ZIP)
//! - [`helpers`] – Point / endpoint / reference parsing
//! - [`chart`] – Stateflow chart parsing
//! - [`graphical_interface`] – `graphicalInterface.json` types
//! - [`library`] – Library `.slx` file resolution

pub mod chart;
pub mod graphical_interface;
pub mod helpers;
pub mod library;
pub mod source;

// Re-export key types at the parser module level for backward compatibility.
pub use chart::annotate_matlab_function_names;
pub use graphical_interface::*;
pub use helpers::{parse_endpoint, parse_points, resolve_system_reference};
pub use library::*;
pub use source::*;

use crate::model::*;
use crate::simulink_libraries::stubs;
use anyhow::{Context, Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use rayon::prelude::*;
use roxmltree::Document;
use std::collections::BTreeMap;

/// Core Simulink parser. Generic over [`ContentSource`] so it can read from
/// the filesystem ([`FsSource`]) or from a ZIP archive ([`ZipSource`]).
pub struct SimulinkParser<S: ContentSource> {
    root_dir: Utf8PathBuf,
    source: S,
    charts_by_id: BTreeMap<u32, Chart>,
    system_to_chart_map: BTreeMap<String, u32>,
    sid_to_chart_id: BTreeMap<String, u32>,
    systems_shallow_by_path: BTreeMap<String, System>,
}

/// A resolved library `.slx`: its root system plus the Stateflow charts the
/// library's own parser collected. Charts are cached alongside the system so
/// [`SimulinkParser::resolve_library_references_report_with_charts`] can
/// graft them into the host model's chart tables.
struct LibraryCacheEntry {
    system: System,
    charts: BTreeMap<u32, Chart>,
    names: BTreeMap<String, u32>,
}

impl LibraryCacheEntry {
    fn bare(system: System) -> Self {
        Self {
            system,
            charts: BTreeMap::new(),
            names: BTreeMap::new(),
        }
    }
}

/// Receives Stateflow charts found inside resolved library `.slx` files and
/// merges them into the host parser's `charts_by_id`/`system_to_chart_map`
/// under the host block path, remapping chart ids to avoid collisions.
struct LibraryChartSink<'a> {
    charts: &'a mut BTreeMap<u32, Chart>,
    names: &'a mut BTreeMap<String, u32>,
    next_id: u32,
}

impl LibraryChartSink<'_> {
    /// Merge the library charts belonging to the grafted block.
    ///
    /// `lib_block_path` is the `SourceBlock` path inside the library (e.g.
    /// `safe_smooth_reference`); library chart names are paths relative to
    /// the library root (e.g. `safe_smooth_reference/hold_pos_vel`). Only
    /// charts at or below `lib_block_path` belong to the grafted subtree —
    /// charts elsewhere in the library are skipped. `host_rel` is the host
    /// block path without a leading slash; the merged chart name becomes
    /// `host_rel/<suffix>` (or `host_rel` when the referenced block IS the
    /// MATLAB Function).
    fn merge_library_charts(
        &mut self,
        lib_charts: &BTreeMap<u32, Chart>,
        lib_names: &BTreeMap<String, u32>,
        lib_block_path: &str,
        host_rel: &str,
    ) {
        let lib_prefix = format!(
            "{}/",
            crate::parser::helpers::clean_whitespace(lib_block_path)
        );
        let lib_leaf = lib_prefix.trim_end_matches('/');
        for (name, id) in lib_names {
            let clean = crate::parser::helpers::clean_whitespace(name);
            let suffix = if clean == lib_leaf {
                ""
            } else if let Some(s) = clean.strip_prefix(&lib_prefix) {
                s
            } else {
                continue;
            };
            let Some(chart) = lib_charts.get(id) else {
                continue;
            };
            let new_id = self.next_id;
            self.next_id += 1;
            let mut chart = chart.clone();
            chart.id = Some(new_id);
            let full = if suffix.is_empty() {
                host_rel.to_string()
            } else {
                format!("{host_rel}/{suffix}")
            };
            chart.name = Some(full.clone());
            self.charts.insert(new_id, chart);
            self.names.insert(full, new_id);
        }
    }
}

impl<S: ContentSource> SimulinkParser<S> {
    pub fn new(root_dir: impl AsRef<Utf8Path>, source: S) -> Self {
        Self {
            root_dir: root_dir.as_ref().to_path_buf(),
            source,
            charts_by_id: BTreeMap::new(),
            system_to_chart_map: BTreeMap::new(),
            sid_to_chart_id: BTreeMap::new(),
            systems_shallow_by_path: BTreeMap::new(),
        }
    }

    /// Parse a system XML file into a [`System`], resolving subsystem references.
    pub fn parse_system_file(&mut self, path: impl AsRef<Utf8Path>) -> Result<System> {
        let path = path.as_ref();
        self.try_parse_stateflow_for(path);
        self.try_preload_systems_for(path);
        let text = self.source.read_to_string(path)?;
        let doc =
            Document::parse(&text).with_context(|| format!("Failed to parse XML {}", path))?;
        let system_node = doc
            .descendants()
            .find(|n| n.has_tag_name("System"))
            .ok_or_else(|| anyhow!("No <System> root in {}", path))?;
        let base_dir_owned: Utf8PathBuf = path
            .parent()
            .map(|p| p.to_owned())
            .unwrap_or_else(|| self.root_dir.clone());
        let mut sys = crate::block::parse_system_shallow(system_node, base_dir_owned.as_path())?;
        self.link_system_refs(&mut sys, base_dir_owned.as_path());
        Ok(sys)
    }

    /// Parse a Stateflow chart XML file.
    pub fn parse_chart_file(&mut self, path: impl AsRef<Utf8Path>) -> Result<Chart> {
        let path = path.as_ref();
        let text = self.source.read_to_string(path)?;
        chart::parse_chart_from_text(&text, Some(path.as_str()))
    }

    /// Parse `simulink/graphicalInterface.json`.
    pub fn parse_graphical_interface_file(
        &mut self,
        path: impl AsRef<Utf8Path>,
    ) -> Result<GraphicalInterface> {
        let path = path.as_ref();
        let text = self.source.read_to_string(path)?;
        let v: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("Failed to parse JSON {}", path))?;
        let gi_value = v
            .get("GraphicalInterface")
            .ok_or_else(|| anyhow!("Missing top-level 'GraphicalInterface' object in {}", path))?;
        let gi: GraphicalInterface = serde_json::from_value(gi_value.clone())
            .with_context(|| format!("Failed to deserialize GraphicalInterface in {}", path))?;
        Ok(gi)
    }

    /// Return list of library names from `graphicalInterface.json`.
    pub fn graphical_interface_library_names(
        &mut self,
        path: impl AsRef<Utf8Path>,
    ) -> Result<Vec<String>> {
        let gi = self.parse_graphical_interface_file(path)?;
        Ok(gi.library_names())
    }

    /// Return `LIBRARY_BLOCK` references from `graphicalInterface.json`, grouped by library name.
    pub fn graphical_interface_library_block_references_by_library(
        &mut self,
        path: impl AsRef<Utf8Path>,
    ) -> Result<std::collections::BTreeMap<String, Vec<ExternalFileReference>>> {
        let gi = self.parse_graphical_interface_file(path)?;
        Ok(gi.library_block_references_by_library())
    }

    /// Resolve library references in a parsed system.
    pub fn resolve_library_references(
        system: &mut System,
        lib_paths: &[Utf8PathBuf],
    ) -> Result<()> {
        Self::resolve_library_references_report(system, lib_paths)?;
        Ok(())
    }

    /// Resolve library references and return a structured report of what
    /// resolved where and what stayed missing (R-13: reports instead of
    /// warnings only).
    pub fn resolve_library_references_report(
        system: &mut System,
        lib_paths: &[Utf8PathBuf],
    ) -> Result<crate::parser::library::LibraryResolutionReport> {
        Self::resolve_library_references_report_impl(system, lib_paths, None)
    }

    /// Like [`Self::resolve_library_references_report`] but additionally
    /// merges Stateflow charts discovered inside resolved library `.slx`
    /// files into this parser's chart tables. Chart names are namespaced
    /// under the host block path (e.g. a library chart
    /// `safe_smooth_reference/hold_pos_vel` grafted at
    /// `Ctrl/safe_smooth_reference` becomes
    /// `Ctrl/safe_smooth_reference/hold_pos_vel`), chart ids are remapped
    /// to avoid collisions, and `chart.name` is rewritten to the merged
    /// path — so `get_charts()`/`get_system_to_chart_map()` cover library
    /// MATLAB Functions exactly like model-local ones.
    pub fn resolve_library_references_report_with_charts(
        &mut self,
        system: &mut System,
        lib_paths: &[Utf8PathBuf],
    ) -> Result<crate::parser::library::LibraryResolutionReport> {
        let next_id = self.charts_by_id.keys().next_back().copied().unwrap_or(0) + 1;
        let mut sink = LibraryChartSink {
            charts: &mut self.charts_by_id,
            names: &mut self.system_to_chart_map,
            next_id,
        };
        Self::resolve_library_references_report_impl(system, lib_paths, Some(&mut sink))
    }

    fn resolve_library_references_report_impl(
        system: &mut System,
        lib_paths: &[Utf8PathBuf],
        chart_sink: Option<&mut LibraryChartSink<'_>>,
    ) -> Result<crate::parser::library::LibraryResolutionReport> {
        use std::collections::HashMap;
        let mut library_cache: HashMap<String, LibraryCacheEntry> = HashMap::new();
        let mut lib_files: HashMap<String, Utf8PathBuf> = HashMap::new();
        let mut report = crate::parser::library::LibraryResolutionReport::default();
        let resolver = LibraryResolver::new(lib_paths.iter());
        let suppress_missing_external_warnings = lib_paths.is_empty();
        Self::resolve_library_references_recursive(
            system,
            "",
            &resolver,
            &mut library_cache,
            &mut lib_files,
            &mut report,
            suppress_missing_external_warnings,
            chart_sink,
        )?;
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_library_references_recursive(
        system: &mut System,
        system_path: &str,
        resolver: &LibraryResolver,
        cache: &mut std::collections::HashMap<String, LibraryCacheEntry>,
        lib_files: &mut std::collections::HashMap<String, Utf8PathBuf>,
        report: &mut crate::parser::library::LibraryResolutionReport,
        suppress_missing_external_warnings: bool,
        mut chart_sink: Option<&mut LibraryChartSink<'_>>,
    ) -> Result<()> {
        fn warn_yellow(msg: impl AsRef<str>) {
            // ANSI yellow; printed to stderr.
            eprintln!("\x1b[33m[rustylink] Warning: {}\x1b[0m", msg.as_ref());
        }

        fn empty_library_entry() -> LibraryCacheEntry {
            LibraryCacheEntry::bare(System {
                properties: indexmap::IndexMap::new(),
                blocks: Vec::new(),
                lines: Vec::new(),
                annotations: Vec::new(),
                chart: None,
            })
        }

        for block in &mut system.blocks {
            let block_host_path = if system_path.is_empty() {
                format!("/{}", block.name)
            } else {
                format!("{}/{}", system_path, block.name)
            };

            if let Some(source_block) = block.properties.get("SourceBlock").cloned()
                && let Some((lib_name, block_path)) =
                    crate::parser::library::split_source_block_reference(&source_block)
            {
                let lib_name = lib_name.trim();
                let block_path = block_path.trim();
                if !cache.contains_key(lib_name) {
                    // Some virtual libraries include slashes in their logical name
                    // (e.g. "simulink/Logic and Bit").  We therefore check both
                    // the stripped library name and the full SourceBlock value.
                    if crate::parser::library::is_virtual_library(lib_name)
                        || crate::parser::library::is_virtual_library(&source_block)
                    {
                        // For most virtual libraries we just insert an empty system.
                        // Some virtual libraries provide structured metadata so that
                        // the UI can render reasonable placeholders (ports/icons).
                        if let Some(sys) = stubs::virtual_library_initial_system(lib_name) {
                            cache.insert(lib_name.to_string(), LibraryCacheEntry::bare(sys));
                        } else {
                            cache.insert(lib_name.to_string(), empty_library_entry());
                        }
                    } else {
                        let lookup = resolver.locate(std::iter::once(lib_name));
                        if let Some((_, lib_file)) = lookup.found.first() {
                            match Self::parse_library_file(lib_file) {
                                Ok(entry) => {
                                    lib_files.insert(lib_name.to_string(), lib_file.clone());
                                    cache.insert(lib_name.to_string(), entry);
                                }
                                Err(e) => {
                                    // sanitize each piece so stray whitespace doesn't
                                    // create confusing log lines
                                    let lib_name_clean =
                                        crate::parser::helpers::clean_whitespace(lib_name);
                                    let host_clean =
                                        crate::parser::helpers::clean_whitespace(&block_host_path);
                                    warn_yellow(format!(
                                        "failed to parse library '{}' (requested by '{}'): {}",
                                        lib_name_clean, host_clean, e
                                    ));
                                    block.library_missing = true;
                                    report
                                        .missing_libraries
                                        .push((block_host_path.clone(), lib_name.to_string()));
                                    continue;
                                }
                            }
                        } else {
                            if !suppress_missing_external_warnings {
                                let lib_name_clean =
                                    crate::parser::helpers::clean_whitespace(lib_name);
                                let host_clean =
                                    crate::parser::helpers::clean_whitespace(&block_host_path);
                                warn_yellow(format!(
                                    "library '{}' not found (requested by '{}')",
                                    lib_name_clean, host_clean
                                ));
                            }
                            block.library_missing = true;
                            report
                                .missing_libraries
                                .push((block_host_path.clone(), lib_name.to_string()));
                            continue;
                        }
                    }
                }
                // after ensuring the library system is cached, we may need to
                // add a matrix-specific stub block for an unknown name.
                if stubs::is_matrix_library_name(lib_name)
                    && let Some(entry) = cache.get_mut(lib_name)
                {
                    // add missing stub if necessary
                    if !entry.system.blocks.iter().any(|b| b.name == block_path) {
                        entry
                            .system
                            .blocks
                            .push(stubs::create_matrix_stub(block_path));
                    }
                }

                // For Simulink virtual libraries we want to be permissive: any
                // referenced `simulink/...` block should resolve to a stub even
                // if it is not explicitly listed in one of the built-in virtual
                // library metadata modules.
                if crate::parser::library::is_virtual_library(lib_name) {
                    let lib_norm = lib_name.trim().to_ascii_lowercase();
                    let is_simulink_namespace =
                        lib_norm == "simulink" || lib_norm.starts_with("simulink/");
                    if is_simulink_namespace
                        && let Some(entry) = cache.get_mut(lib_name)
                        && !entry.system.blocks.iter().any(|b| b.name == block_path)
                    {
                        // Create a port-less stub: the model's own <PortCounts>
                        // is authoritative, and the rendering layer falls back to
                        // catalog defaults when the model omits a count.  Deriving
                        // stub port counts from the block itself would be circular
                        // and would fill in `None` fields (e.g. a Check block with
                        // `<PortCounts in="1"/>` getting a spurious `out="0"`).
                        entry
                            .system
                            .blocks
                            .push(stubs::create_stub_block(block_path, 0, 0));
                    }
                }
                if let Some(entry) = cache.get(lib_name) {
                    if let Some(lib_block) = Self::find_block_by_name(&entry.system, block_path) {
                        // Merge the library's Stateflow charts for this block
                        // into the host parser's chart tables (namespaced
                        // under the host block path) so MATLAB Functions
                        // inside resolved libraries stay visible.
                        if let Some(sink) = chart_sink.as_deref_mut() {
                            sink.merge_library_charts(
                                &entry.charts,
                                &entry.names,
                                block_path,
                                block_host_path.trim_start_matches('/'),
                            );
                        }
                        if let Some(ref lib_subsystem) = lib_block.subsystem {
                            block.subsystem = Some(lib_subsystem.clone());
                        }
                        // Copy relevant metadata from the library stub so that
                        // the host block can be rendered with proper ports,
                        // etc.  The model's explicit <PortCounts> (e.g. a
                        // SineCosine Reference with out="2") takes priority
                        // over the library stub's default (out="1"): only fill
                        // in fields the model leaves unset.
                        if let Some(ref mut block_pc) = block.port_counts {
                            if let Some(ref lib_pc) = lib_block.port_counts {
                                if block_pc.ins.is_none() {
                                    block_pc.ins = lib_pc.ins;
                                }
                                if block_pc.outs.is_none() {
                                    block_pc.outs = lib_pc.outs;
                                }
                                if block_pc.enable.is_none() {
                                    block_pc.enable = lib_pc.enable;
                                }
                                if block_pc.trigger.is_none() {
                                    block_pc.trigger = lib_pc.trigger;
                                }
                                if block_pc.reset.is_none() {
                                    block_pc.reset = lib_pc.reset;
                                }
                                if block_pc.event.is_none() {
                                    block_pc.event = lib_pc.event;
                                }
                            }
                        } else {
                            block.port_counts = lib_block.port_counts.clone();
                        }
                        // Neither side declared the counts: derive them from the
                        // linked subsystem's own In/Outport blocks.
                        if let Some(ref contents) = block.subsystem {
                            let (ins, outs) = Self::boundary_port_counts(contents);
                            let counts = block.port_counts.get_or_insert_with(PortCounts::default);
                            counts.ins.get_or_insert(ins);
                            counts.outs.get_or_insert(outs);
                        }
                        block.ports = lib_block.ports.clone();

                        block.library_source = Some(lib_name.to_string());
                        block.library_block_path = Some(source_block.clone());
                        if let Some(f) = lib_files.get(lib_name) {
                            report.resolved.push((
                                block_host_path.clone(),
                                lib_name.to_string(),
                                f.to_string(),
                            ));
                        } else {
                            // virtual/stub library — resolved in memory
                            report.resolved.push((
                                block_host_path.clone(),
                                lib_name.to_string(),
                                "<virtual>".to_string(),
                            ));
                        }
                    } else {
                        let extra = if crate::parser::library::is_virtual_library(lib_name) {
                            " (virtual library)"
                        } else {
                            ""
                        };
                        let source_clean = crate::parser::helpers::clean_whitespace(&source_block);
                        let host_clean = crate::parser::helpers::clean_whitespace(&block_host_path);
                        warn_yellow(format!(
                            "library block '{}' not found{} (requested by '{}')",
                            source_clean, extra, host_clean
                        ));
                        report
                            .missing_blocks
                            .push((block_host_path.clone(), source_block.clone()));
                    }
                }
            }
            if let Some(ref mut subsystem) = block.subsystem {
                Self::resolve_library_references_recursive(
                    subsystem,
                    &block_host_path,
                    resolver,
                    cache,
                    lib_files,
                    report,
                    suppress_missing_external_warnings,
                    chart_sink.as_deref_mut(),
                )?;
            }
        }
        Ok(())
    }

    /// Parse a library `.slx` into a [`LibraryCacheEntry`] — its root system
    /// plus the Stateflow charts the library parser collected (charts stay
    /// useful even though the parser itself is dropped).
    fn parse_library_file(lib_path: &Utf8Path) -> Result<LibraryCacheEntry> {
        let file = std::fs::File::open(lib_path.as_std_path())
            .with_context(|| format!("Open library {}", lib_path))?;
        let reader = std::io::BufReader::new(file);
        let mut parser = SimulinkParser::new("", ZipSource::new(reader)?);
        let root = Utf8PathBuf::from("simulink/systems/system_root.xml");
        let system = parser.parse_system_file(&root)?;
        Ok(LibraryCacheEntry {
            system,
            charts: parser.get_charts().clone(),
            names: parser.get_system_to_chart_map().clone(),
        })
    }

    /// Find the block a `SourceBlock` path points at.
    ///
    /// Libraries group their blocks in subsystems, so the path after the
    /// library name (`MyLib/Group/Logic` → `Group/Logic`) walks down the
    /// library's own block tree.  Whitespace is collapsed on both sides: SLX
    /// word-wraps long paths, and a library block's name may itself be
    /// multi-line.
    fn find_block_by_name(system: &System, name: &str) -> Option<Block> {
        fn child<'a>(system: &'a System, name: &str) -> Option<&'a Block> {
            let name = crate::parser::helpers::clean_whitespace(name);
            system
                .blocks
                .iter()
                .find(|b| crate::parser::helpers::clean_whitespace(&b.name) == name)
        }

        // The whole path as one name first: virtual-library stubs are created
        // under their full path (`Sources/Chirp Signal`).
        if let Some(block) = child(system, name) {
            return Some(block.clone());
        }

        let mut segments = name.split('/');
        let mut current = segments.next()?;
        let mut system = system;
        loop {
            let block = child(system, current)?;
            match segments.next() {
                None => return Some(block.clone()),
                Some(next) => {
                    system = block.subsystem.as_deref()?;
                    current = next;
                }
            }
        }
    }

    /// Data port counts implied by a subsystem's boundary blocks.
    ///
    /// A library block often carries no `<PortCounts>` of its own; its ports
    /// are defined by the `Inport`/`Outport` blocks inside it, exactly like a
    /// subsystem stored in the model itself.
    fn boundary_port_counts(system: &System) -> (u32, u32) {
        use crate::simulink_libraries::traits::{SignalRole, block_traits};
        let count = |role: SignalRole| {
            system
                .blocks
                .iter()
                .filter(|b| block_traits(&b.block_type).signal_role == role)
                .count() as u32
        };
        (
            count(SignalRole::BoundaryInput),
            count(SignalRole::BoundaryOutput),
        )
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Stateflow & system preloading
// ────────────────────────────────────────────────────────────────────────────

impl<S: ContentSource> SimulinkParser<S> {
    fn try_parse_stateflow_for(&mut self, system_xml_path: &Utf8Path) {
        let mut found_root: Option<Utf8PathBuf> = None;
        for anc in system_xml_path.ancestors() {
            if anc.file_name() == Some("systems")
                && let Some(parent) = anc.parent()
                && parent.file_name() == Some("simulink")
            {
                found_root = Some(parent.to_path_buf());
                break;
            }
        }
        let sim_root: Utf8PathBuf = found_root.unwrap_or_else(|| self.root_dir.clone());
        let stateflow_dir = sim_root.join("stateflow");
        if let Ok(paths) = self.source.list_dir(&stateflow_dir) {
            let chart_paths: Vec<Utf8PathBuf> = paths
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|f| f.starts_with("chart_") && f.ends_with(".xml"))
                })
                .collect();
            let mut texts: Vec<(String, String)> = Vec::new();
            for p in &chart_paths {
                if let Ok(t) = self.source.read_to_string(p) {
                    texts.push((p.as_str().to_string(), t));
                }
            }
            let parsed: Vec<Chart> = texts
                .par_iter()
                .filter_map(|(p, t)| chart::parse_chart_from_text(t, Some(p)).ok())
                .collect();
            for chart in parsed {
                if let Some(id) = chart.id {
                    let ch = self.charts_by_id.entry(id).or_insert(chart);
                    if let Some(nm) = ch.name.clone() {
                        self.system_to_chart_map.entry(nm).or_insert(id);
                    }
                }
            }
        }
    }

    pub fn get_charts(&self) -> &BTreeMap<u32, Chart> {
        &self.charts_by_id
    }
    pub fn get_system_to_chart_map(&self) -> &BTreeMap<String, u32> {
        &self.system_to_chart_map
    }
    pub fn get_chart(&self, id: u32) -> Option<&Chart> {
        self.charts_by_id.get(&id)
    }
    pub fn get_sid_to_chart_map(&self) -> &BTreeMap<String, u32> {
        &self.sid_to_chart_id
    }

    fn try_preload_systems_for(&mut self, system_xml_path: &Utf8Path) {
        let mut found_root: Option<Utf8PathBuf> = None;
        for anc in system_xml_path.ancestors() {
            if anc.file_name() == Some("systems")
                && let Some(parent) = anc.parent()
                && parent.file_name() == Some("simulink")
            {
                found_root = Some(parent.to_path_buf());
                break;
            }
        }
        let sim_root: Utf8PathBuf = found_root.unwrap_or_else(|| self.root_dir.clone());
        let systems_dir = sim_root.join("systems");
        if let Ok(paths) = self.source.list_dir(&systems_dir) {
            let sys_paths: Vec<Utf8PathBuf> = paths
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|f| f.starts_with("system_") && f.ends_with(".xml"))
                })
                .collect();
            let to_read: Vec<Utf8PathBuf> = sys_paths
                .into_iter()
                .filter(|p| !self.systems_shallow_by_path.contains_key(p.as_str()))
                .collect();
            if to_read.is_empty() {
                return;
            }
            let mut pairs: Vec<(Utf8PathBuf, String)> = Vec::new();
            for p in &to_read {
                if let Ok(t) = self.source.read_to_string(p) {
                    pairs.push((p.clone(), t));
                }
            }
            let parsed: Vec<(Utf8PathBuf, Result<System>)> = pairs
                .par_iter()
                .map(|(p, t)| {
                    let res = Document::parse(t)
                        .with_context(|| format!("Failed to parse XML {}", p))
                        .and_then(|doc| {
                            let sysnode = doc
                                .descendants()
                                .find(|n| n.is_element() && n.has_tag_name("System"))
                                .ok_or_else(|| anyhow!("No <System> root in {}", p))?;
                            let base_dir_owned: Utf8PathBuf = p
                                .parent()
                                .map(|pp| pp.to_owned())
                                .unwrap_or_else(|| systems_dir.clone());
                            crate::block::parse_system_shallow(sysnode, base_dir_owned.as_path())
                        });
                    (p.clone(), res)
                })
                .collect();
            for (p, res) in parsed {
                if let Ok(sys) = res {
                    self.systems_shallow_by_path
                        .insert(p.as_str().to_string(), sys);
                }
            }
        }
    }

    fn link_system_refs(&self, system: &mut System, current_base: &Utf8Path) {
        for blk in &mut system.blocks {
            // Check for system_ref (external reference stored by the parser)
            if let Some(ref ref_name) = blk.system_ref {
                let ref_path = helpers::resolve_system_reference(ref_name, current_base);
                if let Some(sub) = self.systems_shallow_by_path.get(ref_path.as_str()) {
                    let mut sub_cloned = sub.clone();
                    let sub_base_dir = ref_path.parent().unwrap_or(current_base);
                    self.link_system_refs(&mut sub_cloned, sub_base_dir);
                    blk.subsystem = Some(Box::new(sub_cloned));
                }
            } else if let Some(ref mut sub) = blk.subsystem {
                self.link_system_refs(sub, current_base);
            }
        }
    }
}

#[cfg(test)]
mod library_chart_merge_tests {
    use super::*;

    fn chart(id: u32, name: &str) -> Chart {
        Chart {
            id: Some(id),
            name: Some(name.to_string()),
            eml_name: None,
            script: Some("function y = f(u)\ny = u;\nend".to_string()),
            inputs: Vec::new(),
            outputs: Vec::new(),
            parameters: Vec::new(),
            constants: Vec::new(),
            states: Vec::new(),
            transitions: Vec::new(),
            junctions: Vec::new(),
            properties: BTreeMap::new(),
        }
    }

    #[test]
    fn merge_namespaces_charts_under_host_path() {
        let mut charts = BTreeMap::new();
        let mut names = BTreeMap::new();
        charts.insert(7, chart(7, "safe_smooth_reference/hold_pos_vel"));
        charts.insert(8, chart(8, "safe_smooth_reference/safe_smooth_tracker"));
        charts.insert(9, chart(9, "other_lib_block/fn")); // not grafted — skipped
        names.insert("safe_smooth_reference/hold_pos_vel".to_string(), 7);
        names.insert("safe_smooth_reference/safe_smooth_tracker".to_string(), 8);
        names.insert("other_lib_block/fn".to_string(), 9);

        let mut host_charts = BTreeMap::new();
        let mut host_names = BTreeMap::new();
        let mut sink = LibraryChartSink {
            charts: &mut host_charts,
            names: &mut host_names,
            next_id: 100,
        };
        sink.merge_library_charts(
            &charts,
            &names,
            "safe_smooth_reference",
            "Ctrl/safe_smooth_reference",
        );

        assert_eq!(host_charts.len(), 2);
        assert!(host_names.contains_key("Ctrl/safe_smooth_reference/hold_pos_vel"));
        assert!(host_names.contains_key("Ctrl/safe_smooth_reference/safe_smooth_tracker"));
        assert!(!host_names.contains_key("other_lib_block/fn"));
        // ids remapped into the host id space
        let id = host_names["Ctrl/safe_smooth_reference/hold_pos_vel"];
        assert!(id >= 100);
        assert_eq!(
            host_charts[&id].name.as_deref(),
            Some("Ctrl/safe_smooth_reference/hold_pos_vel")
        );
    }

    #[test]
    fn merge_handles_referenced_block_being_the_function() {
        let mut charts = BTreeMap::new();
        let mut names = BTreeMap::new();
        charts.insert(3, chart(3, "bounder"));
        names.insert("bounder".to_string(), 3);

        let mut host_charts = BTreeMap::new();
        let mut host_names = BTreeMap::new();
        let mut sink = LibraryChartSink {
            charts: &mut host_charts,
            names: &mut host_names,
            next_id: 50,
        };
        sink.merge_library_charts(&charts, &names, "bounder", "Model/Bounder");

        assert_eq!(host_names.len(), 1);
        assert!(host_names.contains_key("Model/Bounder"));
    }
}

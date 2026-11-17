//! Agent- and human-readable model maps: the signal **netlist** and the
//! hierarchical **structure map**.
//!
//! Both are derived purely from a parsed [`System`] — no feature gates, no
//! GUI dependencies — and are meant for consumers that need the model's
//! topology without walking the XML-shaped structures themselves (code
//! generators, LLM prompts, linters, documentation).
//!
//! - [`Netlist`] flattens [`crate::model::Line`]/`Branch` trees into plain
//!   `src → dst` edges, resolving `sid`s to block paths. Fan-out produces
//!   one edge per destination; dangling ends stay `None` (honest, never
//!   silently dropped).
//! - [`StructureMap`] mirrors the subsystem tree with per-block kind and
//!   port counts.
//!
//! Both offer `to_text()` for a compact plain-text rendering suitable for
//! pasting into agent prompts or terminal output.

use crate::model::{Block, Branch, EndpointRef, Line, System};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ────────────────────────────────────────────────────────────────────────────
// Netlist
// ────────────────────────────────────────────────────────────────────────────

/// One endpoint of a signal edge: a port on a block.
///
/// `index` is the 1-based Simulink port index (as stored in the XML).
/// `kind` is the raw port type (`"in"`, `"out"`, `"enable"`, `"trigger"`,
/// `"reset"`, `"ifaction"`, …) — kept verbatim so unusual port kinds stay
/// visible instead of being coerced into a smaller enum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortRef {
    /// Full block path relative to the model root, e.g. `Plant/Filter/Gain`.
    /// `sid`s that resolve to no block render as `<sid:N>` — unresolved
    /// references (e.g. deleted blocks) stay visible.
    pub block: String,
    /// Port kind as in the XML (`in`/`out`/control-port kinds).
    pub kind: String,
    /// 1-based port index.
    pub index: u32,
    /// Optional human port name (e.g. a MATLAB Function chart port), filled
    /// by the port-name resolver when the caller supplies one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_name: Option<String>,
}

impl PortRef {
    /// `block:in2` / `block:out1`, optionally with the resolved port name.
    pub fn describe(&self) -> String {
        match &self.port_name {
            Some(n) => format!("{}:{}{} ({})", self.block, self.kind, self.index, n),
            None => format!("{}:{}{}", self.block, self.kind, self.index),
        }
    }
}

/// One directed signal edge `src → dst`.
///
/// An endpoint is `None` for a genuinely unconnected end (dangling line) —
/// the edge is kept rather than dropped so agents see incomplete wiring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalEdge {
    /// Net name: the line's `<Name>` for the trunk edge; a branch's own
    /// name where the branch carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Source port (the line's `<Src>`; `None` = unconnected tail).
    pub src: Option<PortRef>,
    /// Destination port (trunk `<Dst>` or a branch `<Dst>`; `None` = open).
    pub dst: Option<PortRef>,
    /// True when this edge came from a `<Branch>` of a fan-out line.
    pub branch: bool,
}

/// The flattened signal graph of a model.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Netlist {
    pub edges: Vec<SignalEdge>,
    /// Number of [`System::lines`] entries that produced the edges
    /// (edges ≥ lines due to fan-out branches).
    pub line_count: usize,
}

impl SignalEdge {
    /// `src:out1 -> dst:in2   [net name]` — the to_text() line format.
    pub fn describe(&self) -> String {
        let src = self
            .src
            .as_ref()
            .map(PortRef::describe)
            .unwrap_or_else(|| "<open>".to_string());
        let dst = self
            .dst
            .as_ref()
            .map(PortRef::describe)
            .unwrap_or_else(|| "<open>".to_string());
        let name = self
            .name
            .as_deref()
            .map(|n| format!("  [net {n}]"))
            .unwrap_or_default();
        format!("{src} -> {dst}{name}")
    }
}

/// Resolves a display name for a port, e.g. a Stateflow chart's named
/// input/output or an Inport's signal label.
///
/// Called with `(block_path, port_kind, port_index)`; return `None` to
/// leave `port_name` unset. Provided by consumers that own auxiliary
/// port metadata (KICodegen's chart map, an editor's view model, …).
pub type PortNameResolver<'a> = &'a dyn Fn(&str, &str, u32) -> Option<String>;

impl Netlist {
    /// Build the netlist of `root` (and all nested subsystems).
    pub fn of_model(root: &System) -> Self {
        Self::of_model_with_ports(root, &|_, _, _| None)
    }

    /// Variant with a port-name resolver (chart port names, signal labels).
    pub fn of_model_with_ports(root: &System, resolve: PortNameResolver<'_>) -> Self {
        let mut nl = Netlist::default();
        let mut path: Vec<String> = Vec::new();
        collect_system(root, &mut path, resolve, &mut nl);
        nl
    }

    /// All edges touching `block_path` on either end (scoped context).
    pub fn edges_for(&self, block_path: &str) -> Vec<&SignalEdge> {
        self.edges
            .iter()
            .filter(|e| {
                e.src.as_ref().is_some_and(|p| p.block == block_path)
                    || e.dst.as_ref().is_some_and(|p| p.block == block_path)
            })
            .collect()
    }

    /// All edges touching any of `block_paths` — a copy of this netlist
    /// restricted to those edges (`line_count` preserved from the source
    /// so callers can report "N of M").
    pub fn subset_for(&self, block_paths: &[&str]) -> Netlist {
        Netlist {
            edges: self
                .edges
                .iter()
                .filter(|e| {
                    let touch = |p: &Option<PortRef>| {
                        p.as_ref().is_some_and(|p| {
                            block_paths.iter().any(|b| *b == p.block)
                        })
                    };
                    touch(&e.src) || touch(&e.dst)
                })
                .cloned()
                .collect(),
            line_count: self.line_count,
        }
    }

    /// Compact plain-text rendering, one edge per line:
    /// `src:out1 -> dst:in2   [net name]`.
    pub fn to_text(&self) -> String {
        let mut s = String::with_capacity(self.edges.len() * 64);
        s.push_str(&format!(
            "# Netlist: {} edges ({} lines)\n",
            self.edges.len(),
            self.line_count
        ));
        for e in &self.edges {
            s.push_str(&e.describe());
            s.push('\n');
        }
        s
    }
}

/// Resolved datatype for an `Inherit:`-declared port.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeResolution {
    /// Resolved Simulink datatype when determinable ("double", "uint8", …).
    pub data_type: Option<String>,
    /// Short provenance or failure reason — `OutDataTypeStr on Sub/Gain`,
    /// `constant implicit double`, `unresolved: Gain output not declared`.
    pub via: String,
}

/// Resolves `Inherit:` port datatypes by following netlist drivers
/// upstream.
///
/// What it can do: direct drivers, declared `OutDataTypeStr` params,
/// Stateflow chart output types (via the caller's lookup), Constants
/// (implicit `double`), and **subsystem boundary recursion both ways** —
/// an `Inport` inside a subsystem resolves through the parent-level edge
/// into the enclosing block; a `SubSystem` output resolves through its
/// internal `Outport`'s driver.
///
/// What it is NOT: a full Simulink type-propagation engine. Drivers that
/// themselves inherit (Gain, Sum, Switch, …) with no declared type
/// resolve to `unresolved`, honestly named in `via`.
pub struct TypeResolver<'a> {
    net: &'a Netlist,
    /// full block path (root level = bare name) → block
    blocks: std::collections::BTreeMap<String, &'a Block>,
}

impl<'a> TypeResolver<'a> {
    /// Build a resolver over `net` with `root`'s block tree for
    /// boundary/param lookups.
    pub fn of_model(net: &'a Netlist, root: &'a System) -> Self {
        let mut blocks = std::collections::BTreeMap::new();
        fn rec<'b>(
            sys: &'b System,
            path: &mut Vec<String>,
            out: &mut std::collections::BTreeMap<String, &'b Block>,
        ) {
            for b in &sys.blocks {
                let full = if path.is_empty() {
                    b.name.clone()
                } else {
                    format!("{}/{}", path.join("/"), b.name)
                };
                out.insert(full.clone(), b);
                if let Some(sub) = &b.subsystem {
                    path.push(b.name.clone());
                    rec(sub, path, out);
                    path.pop();
                }
            }
        }
        rec(root, &mut Vec::new(), &mut blocks);
        TypeResolver { net, blocks }
    }

    /// Resolve the effective type arriving at `block:in<index>`.
    /// `chart_out_type(path, out_index)` supplies declared output types
    /// for MATLAB-Function drivers (they live outside the block model);
    /// return `None` for unknown/non-chart blocks.
    pub fn resolve_input(
        &self,
        block: &str,
        in_index: u32,
        chart_out_type: &dyn Fn(&str, u32) -> Option<String>,
    ) -> TypeResolution {
        let mut visited = std::collections::BTreeSet::new();
        let drivers: Vec<&PortRef> = self
            .net
            .edges
            .iter()
            .filter(|e| {
                e.dst.as_ref().is_some_and(|d| {
                    d.block == block && d.kind == "in" && d.index == in_index
                })
            })
            .filter_map(|e| e.src.as_ref())
            .collect();
        if drivers.is_empty() {
            return unresolved("no driver edges");
        }
        let parts: Vec<TypeResolution> = drivers
            .iter()
            .map(|p| self.resolve_port(p, 0, &mut visited, chart_out_type))
            .collect();
        combine_resolutions(parts)
    }

    fn resolve_port(
        &self,
        p: &PortRef,
        depth: usize,
        visited: &mut std::collections::BTreeSet<(String, String, u32)>,
        chart_out_type: &dyn Fn(&str, u32) -> Option<String>,
    ) -> TypeResolution {
        if depth > 8 {
            return unresolved("depth limit");
        }
        if !visited.insert((p.block.clone(), p.kind.clone(), p.index)) {
            return unresolved("feedback cycle");
        }
        let Some(b) = self.blocks.get(&p.block) else {
            return unresolved("driver block not in model");
        };
        // 1. Declared output type wins.
        if let Some(t) = declared_out_type(b) {
            return resolved(t, format!("OutDataTypeStr on {}", p.block));
        }
        // 2. MATLAB Function driver → caller's chart-port table.
        if b.is_matlab_function {
            return match chart_out_type(&p.block, p.index) {
                Some(t) => resolved(t, format!("chart output on {}", p.block)),
                None => unresolved("chart output type not declared"),
            };
        }
        match b.block_type.as_str() {
            // 3. Inport inside a subsystem: the type arrives via the
            //    parent-level edge into the enclosing block.
            "Inport" => {
                let Some(parent) = p.block.rsplit_once('/').map(|(x, _)| x) else {
                    return unresolved("root model input (type set externally)");
                };
                let k = b
                    .properties
                    .get("Port")
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .unwrap_or(p.index);
                self.follow_inbound(parent, k, depth, visited, chart_out_type)
            }
            // 4. SubSystem output: descend to the internal Outport driver.
            _ if b.subsystem.is_some() => {
                let Some(sub) = &b.subsystem else {
                    return unresolved("no subsystem");
                };
                let outport = sub.blocks.iter().find(|c| {
                    c.block_type == "Outport"
                        && c.properties
                            .get("Port")
                            .and_then(|v| v.trim().parse::<u32>().ok())
                            .unwrap_or(1)
                            == p.index
                });
                match outport {
                    Some(o) => self.follow_inbound(
                        &format!("{}/{}", p.block, o.name),
                        1,
                        depth,
                        visited,
                        chart_out_type,
                    ),
                    None => unresolved("subsystem outport not found"),
                }
            }
            // 5. Constants default to double in Simulink.
            "Constant" => resolved(
                "double".into(),
                format!("constant implicit double ({})", p.block),
            ),
            other => unresolved(&format!("{other} output type not declared")),
        }
    }

    /// Resolve every driver of `block:in<index>` and combine.
    fn follow_inbound(
        &self,
        block: &str,
        index: u32,
        depth: usize,
        visited: &mut std::collections::BTreeSet<(String, String, u32)>,
        chart_out_type: &dyn Fn(&str, u32) -> Option<String>,
    ) -> TypeResolution {
        let srcs: Vec<&PortRef> = self
            .net
            .edges
            .iter()
            .filter(|e| {
                e.dst.as_ref().is_some_and(|d| {
                    d.block == block && d.kind == "in" && d.index == index
                })
            })
            .filter_map(|e| e.src.as_ref())
            .collect();
        if srcs.is_empty() {
            return unresolved("no inbound edges");
        }
        combine_resolutions(
            srcs.iter()
                .map(|p| self.resolve_port(p, depth + 1, visited, chart_out_type))
                .collect(),
        )
    }
}

fn resolved(t: String, via: String) -> TypeResolution {
    TypeResolution { data_type: Some(t), via }
}
fn unresolved(via: &str) -> TypeResolution {
    TypeResolution { data_type: None, via: format!("unresolved: {via}") }
}

/// A usable `OutDataTypeStr`: present, non-empty, and not itself an
/// `Inherit:` directive.
fn declared_out_type(b: &Block) -> Option<String> {
    let v = b.properties.get("OutDataTypeStr")?.trim();
    if v.is_empty() || v.starts_with("Inherit") {
        None
    } else {
        Some(v.to_string())
    }
}

/// Multiple drivers must agree; disagreement or any unknown → `None`.
fn combine_resolutions(parts: Vec<TypeResolution>) -> TypeResolution {
    let mut types = parts.iter().filter_map(|p| p.data_type.clone());
    let first = types.next();
    let agree = first.is_some() && types.all(|t| t == *first.as_ref().unwrap());
    if agree && parts.iter().all(|p| p.data_type.is_some()) {
        TypeResolution {
            data_type: first,
            via: parts
                .iter()
                .map(|p| p.via.clone())
                .collect::<Vec<_>>()
                .join(" | "),
        }
    } else {
        TypeResolution {
            data_type: None,
            via: format!(
                "unresolved: [{}]",
                parts
                    .iter()
                    .map(|p| match &p.data_type {
                        Some(t) => t.clone(),
                        None => p.via.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// `sid → block name` map for one system level, then recurse into
/// subsystem children.
fn collect_system(
    sys: &System,
    path: &mut Vec<String>,
    resolve: PortNameResolver<'_>,
    nl: &mut Netlist,
) {
    let by_sid: BTreeMap<&str, &str> = sys
        .blocks
        .iter()
        .filter_map(|b| b.sid.as_deref().map(|sid| (sid, b.name.as_str())))
        .collect();
    let block_path = |name: &str| -> String {
        if path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", path.join("/"), name)
        }
    };
    let port = |ep: &EndpointRef| -> PortRef {
        let name = by_sid.get(ep.sid.as_str());
        let block = name
            .map(|n| block_path(n))
            .unwrap_or_else(|| format!("<sid:{}>", ep.sid));
        PortRef {
            port_name: resolve(&block, &ep.port_type, ep.port_index),
            block,
            kind: ep.port_type.clone(),
            index: ep.port_index,
        }
    };

    for line in &sys.lines {
        nl.line_count += 1;
        collect_line(line, &port, nl);
    }
    for blk in &sys.blocks {
        if let Some(sub) = &blk.subsystem {
            path.push(blk.name.clone());
            collect_system(sub, path, resolve, nl);
            path.pop();
        }
    }
}

/// One [`Line`] = trunk edge + every nested branch edge (same src).
fn collect_line(line: &Line, port: &dyn Fn(&EndpointRef) -> PortRef, nl: &mut Netlist) {
    let src = line.src.as_ref().map(|e| port(e));
    nl.edges.push(SignalEdge {
        name: line.name.clone(),
        src: src.clone(),
        dst: line.dst.as_ref().map(|e| port(e)),
        branch: false,
    });
    collect_branches(&line.branches, &line.name, &src, port, nl);
}

fn collect_branches(
    branches: &[Branch],
    parent_name: &Option<String>,
    src: &Option<PortRef>,
    port: &dyn Fn(&EndpointRef) -> PortRef,
    nl: &mut Netlist,
) {
    for b in branches {
        // A branch's own name wins over the trunk line's name.
        let name = b.name.clone().or_else(|| parent_name.clone());
        nl.edges.push(SignalEdge {
            name: name.clone(),
            src: src.clone(),
            dst: b.dst.as_ref().map(|e| port(e)),
            branch: true,
        });
        collect_branches(&b.branches, &name, src, port, nl);
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Structure map
// ────────────────────────────────────────────────────────────────────────────

/// One node of the model hierarchy: a block (or the model root).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructureNode {
    /// Block name; the root node carries the model name.
    pub name: String,
    /// Display kind: `SubSystem`, `MATLAB Function`, `Inport`, `Gain`, …
    /// (`is_matlab_function` wins over the raw block type).
    pub kind: String,
    /// Input ports (from `<PortCounts>` or the ports vec when absent).
    pub ins: Option<u32>,
    /// Output ports.
    pub outs: Option<u32>,
    /// Optional short extra detail — constant value, missing-library note,
    /// chart id — supplied via the node-detail resolver or derived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Child blocks (only `SubSystem`/reference-resolved blocks have any).
    pub children: Vec<StructureNode>,
}

/// The hierarchical structure of a model, root node = the model itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructureMap {
    pub root: StructureNode,
}

/// Supplies the `detail` field for a node, given its full path and block.
pub type NodeDetailResolver<'a> = &'a dyn Fn(&str, &Block) -> Option<String>;

impl StructureMap {
    /// Build the structure map of `root` under `model_name`.
    pub fn of_model(root: &System, model_name: &str) -> Self {
        Self::of_model_with_detail(root, model_name, &|_, _| None)
    }

    /// Variant with a per-node detail resolver (chart ids, annotations).
    pub fn of_model_with_detail(
        root: &System,
        model_name: &str,
        detail: NodeDetailResolver<'_>,
    ) -> Self {
        let mut path = Vec::new();
        StructureMap {
            root: StructureNode {
                name: model_name.to_string(),
                kind: "Model".to_string(),
                ins: None,
                outs: None,
                detail: None,
                children: root
                    .blocks
                    .iter()
                    .map(|b| node_of(b, &mut path, detail))
                    .collect(),
            },
        }
    }

    /// Indented plain-text tree, one line per block:
    /// `- Name (Kind) [in:2 out:1] — detail`.
    pub fn to_text(&self) -> String {
        let mut s = format!("# Structure\n- {} ({})\n", self.root.name, self.root.kind);
        for c in &self.root.children {
            render_node(c, 1, &mut s);
        }
        s
    }

    /// Depth-first iterator over `(path, node)` pairs — handy for lookups.
    pub fn visit(&self) -> Vec<(String, &StructureNode)> {
        let mut out = Vec::new();
        fn rec<'a>(n: &'a StructureNode, p: &mut Vec<&'a str>, out: &mut Vec<(String, &'a StructureNode)>) {
            p.push(n.name.as_str());
            out.push((p.join("/"), n));
            for c in &n.children {
                rec(c, p, out);
            }
            p.pop();
        }
        let mut p = Vec::new();
        rec(&self.root, &mut p, &mut out);
        out
    }
}

fn node_of(b: &Block, path: &mut Vec<String>, detail: NodeDetailResolver<'_>) -> StructureNode {
    let full = if path.is_empty() {
        b.name.clone()
    } else {
        format!("{}/{}", path.join("/"), b.name)
    };
    let kind = if b.is_matlab_function {
        "MATLAB Function".to_string()
    } else {
        b.block_type.clone()
    };
    let (ins, outs) = port_counts_of(b);
    let det = match (inherent_detail(b), detail(&full, b)) {
        (Some(a), Some(e)) if !e.is_empty() => Some(format!("{a}; {e}")),
        (a @ Some(_), _) => a,
        (None, e) => e,
    };
    let children = b
        .subsystem
        .as_deref()
        .map(|sub| {
            path.push(b.name.clone());
            let kids: Vec<StructureNode> =
                sub.blocks.iter().map(|c| node_of(c, path, detail)).collect();
            path.pop();
            kids
        })
        .unwrap_or_default();
    StructureNode {
        name: b.name.clone(),
        kind,
        ins,
        outs,
        detail: det,
        children,
    }
}

fn port_counts_of(b: &Block) -> (Option<u32>, Option<u32>) {
    if let Some(pc) = &b.port_counts {
        if pc.ins.is_some() || pc.outs.is_some() {
            return (pc.ins, pc.outs);
        }
    }
    // Fall back to counting typed ports in the ports vec.
    let ins = b
        .ports
        .iter()
        .filter(|p| p.port_type == "in")
        .count() as u32;
    let outs = b
        .ports
        .iter()
        .filter(|p| p.port_type == "out")
        .count() as u32;
    (
        (ins > 0).then_some(ins),
        (outs > 0).then_some(outs),
    )
}

/// Details derivable from the block alone (no external knowledge needed):
/// constant values, missing-library markers, commented-out flags.
fn inherent_detail(b: &Block) -> Option<String> {
    let mut parts = Vec::new();
    if b.commented {
        parts.push("commented out".to_string());
    }
    if b.library_missing {
        let src = b
            .library_block_path
            .as_deref()
            .or(b.library_source.as_deref())
            .unwrap_or("?");
        parts.push(format!("library missing: {src}"));
    }
    if let Some(v) = &b.value
        && !v.trim().is_empty()
        && v.len() <= 60
    {
        let v = v.trim();
        match crate::expr::describe_const_expr(v) {
            // only annotate when the description adds information
            Some(desc) if desc != v => parts.push(format!("value = {v} (= {desc})")),
            _ => parts.push(format!("value = {v}")),
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("; ")) }
}

fn render_node(n: &StructureNode, depth: usize, s: &mut String) {
    let indent = "  ".repeat(depth);
    let ports = match (n.ins, n.outs) {
        (Some(i), Some(o)) => format!(" [in:{i} out:{o}]"),
        (Some(i), None) => format!(" [in:{i}]"),
        (None, Some(o)) => format!(" [out:{o}]"),
        (None, None) => String::new(),
    };
    let detail = n
        .detail
        .as_deref()
        .map(|d| format!(" — {d}"))
        .unwrap_or_default();
    s.push_str(&format!("{indent}- {} ({}){}{}\n", n.name, n.kind, ports, detail));
    for c in &n.children {
        render_node(c, depth + 1, s);
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Tests
// ────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use indexmap::IndexMap;

    fn block(name: &str, sid: &str, kind: &str) -> Block {
        Block {
            block_type: kind.to_string(),
            name: name.to_string(),
            sid: Some(sid.to_string()),
            tag_name: "Block".to_string(),
            position: None,
            zorder: None,
            commented: false,
            name_location: NameLocation::Bottom,
            is_matlab_function: false,
            value: None,
            value_kind: ValueKind::Unknown,
            value_rows: None,
            value_cols: None,
            properties: IndexMap::new(),
            ref_properties: Default::default(),
            port_counts: None,
            ports: Vec::new(),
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

    fn ep(sid: &str, kind: &str, idx: u32) -> EndpointRef {
        EndpointRef {
            sid: sid.to_string(),
            port_type: kind.to_string(),
            port_index: idx,
        }
    }

    fn line(name: Option<&str>, src: EndpointRef, dst: EndpointRef) -> Line {
        Line {
            name: name.map(str::to_string),
            zorder: None,
            src: Some(src),
            dst: Some(dst),
            points: Vec::new(),
            labels: None,
            branches: Vec::new(),
            properties: IndexMap::new(),
        }
    }

    fn system(blocks: Vec<Block>, lines: Vec<Line>) -> System {
        System {
            properties: IndexMap::new(),
            blocks,
            lines,
            annotations: Vec::new(),
            chart: None,
        }
    }

    /// Type-resolution fixture:
    /// `Ext(int16) → Sub:in1`; inside Sub `Inp:out → Outp:in`;
    /// `Sub:out → C:in1` (descend + boundary chain to Ext);
    /// `K(double) → C:in2`; `G(undeclared) → C:in3`; `C:out → C2:in1`.
    fn type_fixture() -> System {
        let mut ext = block("Ext", "10", "Constant");
        ext.properties
            .insert("OutDataTypeStr".to_string(), "int16".to_string());
        let mut inp = block("Inp", "21", "Inport");
        inp.properties.insert("Port".to_string(), "1".to_string());
        let mut outp = block("Outp", "22", "Outport");
        outp.properties.insert("Port".to_string(), "1".to_string());
        let mut sub = block("Sub", "20", "SubSystem");
        sub.subsystem = Some(Box::new(system(
            vec![inp, outp],
            vec![line(None, ep("21", "out", 1), ep("22", "in", 1))],
        )));
        let mut c = block("C", "30", "SubSystem");
        c.is_matlab_function = true;
        let mut c2 = block("C2", "31", "SubSystem");
        c2.is_matlab_function = true;
        system(
            vec![
                ext,
                sub,
                c,
                c2,
                block("K", "50", "Constant"),
                block("G", "40", "Gain"),
            ],
            vec![
                line(None, ep("10", "out", 1), ep("20", "in", 1)),
                line(None, ep("20", "out", 1), ep("30", "in", 1)),
                line(None, ep("50", "out", 1), ep("30", "in", 2)),
                line(None, ep("40", "out", 1), ep("30", "in", 3)),
                line(None, ep("30", "out", 1), ep("31", "in", 1)),
            ],
        )
    }

    #[test]
    fn resolves_declared_via_boundary_chain() {
        let sys = type_fixture();
        let net = Netlist::of_model(&sys);
        let r = TypeResolver::of_model(&net, &sys);
        let no_chart = |_: &str, _: u32| None;
        // C:in1 ← Sub:out1 → Outp:in1 ← Inp:out → Sub:in1 ← Ext (int16)
        let t = r.resolve_input("C", 1, &no_chart);
        assert_eq!(t.data_type.as_deref(), Some("int16"), "via: {}", t.via);
        assert!(t.via.contains("OutDataTypeStr"));
    }

    #[test]
    fn resolves_constant_implicit_and_chart() {
        let sys = type_fixture();
        let net = Netlist::of_model(&sys);
        let r = TypeResolver::of_model(&net, &sys);
        let chart_ty = |b: &str, i: u32| {
            (b == "C" && i == 1).then(|| "uint8".to_string())
        };
        assert_eq!(
            r.resolve_input("C", 2, &chart_ty).data_type.as_deref(),
            Some("double")
        );
        assert_eq!(
            r.resolve_input("C2", 1, &chart_ty).data_type.as_deref(),
            Some("uint8")
        );
    }

    #[test]
    fn unresolved_when_driver_undeclared() {
        let sys = type_fixture();
        let net = Netlist::of_model(&sys);
        let r = TypeResolver::of_model(&net, &sys);
        let no_chart = |_: &str, _: u32| None;
        let t = r.resolve_input("C", 3, &no_chart);
        assert_eq!(t.data_type, None);
        assert!(t.via.contains("Gain"), "via: {}", t.via);
        // No driver at all.
        assert_eq!(r.resolve_input("C", 9, &no_chart).data_type, None);
    }

    /// root: In1 → Fcn → Gain →(trunk) Out1 and (branch) Out2;
    /// sub W: W1 → W2.
    fn fixture() -> System {
        let mut fcn = block("Fcn", "2", "SubSystem");
        fcn.is_matlab_function = true;
        fcn.port_counts = Some(PortCounts {
            ins: Some(1),
            outs: Some(1),
            ..Default::default()
        });
        let mut sub = block("W", "7", "SubSystem");
        sub.subsystem = Some(Box::new(system(
            vec![block("W1", "70", "Inport"), block("W2", "71", "Outport")],
            vec![line(None, ep("70", "out", 1), ep("71", "in", 1))],
        )));
        let mut fan = line(
            Some("g"),
            ep("3", "out", 1),
            ep("4", "in", 1),
        );
        fan.branches.push(Branch {
            name: Some("g2".to_string()),
            zorder: None,
            dst: Some(ep("5", "in", 1)),
            points: Vec::new(),
            labels: None,
            branches: Vec::new(),
            properties: IndexMap::new(),
        });
        system(
            vec![
                block("In1", "1", "Inport"),
                fcn,
                block("Gain", "3", "Gain"),
                block("Out1", "4", "Outport"),
                block("Out2", "5", "Outport"),
                sub,
            ],
            vec![
                line(None, ep("1", "out", 1), ep("2", "in", 1)),
                line(Some("x"), ep("2", "out", 1), ep("3", "in", 1)),
                fan,
            ],
        )
    }

    #[test]
    fn netlist_flattens_fanout_and_recursion() {
        let nl = Netlist::of_model(&fixture());
        assert_eq!(nl.line_count, 4);
        assert_eq!(nl.edges.len(), 5); // 3 trunk + 1 branch + 1 inner
        let text = nl.to_text();
        assert!(text.contains("In1:out1 -> Fcn:in1"));
        assert!(text.contains("Fcn:out1 -> Gain:in1  [net x]"));
        assert!(text.contains("Gain:out1 -> Out1:in1  [net g]"));
        assert!(text.contains("Gain:out1 -> Out2:in1  [net g2]"));
        assert!(text.contains("W/W1:out1 -> W/W2:in1"));
    }

    #[test]
    fn netlist_dangling_and_unresolved_stay_visible() {
        let mut sys = fixture();
        sys.lines.push(Line {
            name: None,
            zorder: None,
            src: None, // dangling tail
            dst: Some(ep("3", "in", 1)),
            points: Vec::new(),
            labels: None,
            branches: Vec::new(),
            properties: IndexMap::new(),
        });
        sys.lines.push(line(
            None,
            ep("999", "out", 1), // sid resolves to nothing
            ep("4", "in", 1),
        ));
        let text = Netlist::of_model(&sys).to_text();
        assert!(text.contains("<open> -> Gain:in1"));
        assert!(text.contains("<sid:999>:out1 -> Out1:in1"));
    }

    #[test]
    fn netlist_port_names_and_edges_for() {
        let nl = Netlist::of_model_with_ports(&fixture(), &|block, kind, idx| {
            (block == "Fcn" && kind == "out" && idx == 1).then(|| "y".to_string())
        });
        let text = nl.to_text();
        assert!(text.contains("Fcn:out1 (y) -> Gain:in1"));
        assert_eq!(nl.edges_for("Fcn").len(), 2);
        assert_eq!(nl.edges_for("Gain").len(), 3); // in + 2 out (fan-out)
    }

    #[test]
    fn structure_tree_and_text() {
        let sm = StructureMap::of_model(&fixture(), "mymodel");
        let text = sm.to_text();
        assert!(text.contains("- mymodel (Model)"));
        assert!(text.contains("- Fcn (MATLAB Function) [in:1 out:1]"));
        assert!(text.contains("- W (SubSystem)"));
        assert!(text.contains("- W2 (Outport)"));
        // visit() yields full paths.
        let paths: Vec<String> = sm.visit().iter().map(|(p, _)| p.clone()).collect();
        assert!(paths.contains(&"mymodel/W/W1".to_string()));
        assert!(paths.contains(&"mymodel/Fcn".to_string()));
    }

    #[test]
    fn structure_details_and_comment_flag() {
        let mut c = block("K", "9", "Constant");
        c.value = Some("3.14".to_string());
        let mut d = block("Dead", "10", "Gain");
        d.commented = true;
        let sys = system(vec![c, d], vec![]);
        let text = StructureMap::of_model(&sys, "m").to_text();
        assert!(text.contains("value = 3.14"));
        assert!(text.contains("commented out"));
    }

    #[test]
    fn empty_system_produces_empty_maps() {
        let sys = system(vec![], vec![]);
        assert_eq!(Netlist::of_model(&sys).edges.len(), 0);
        assert_eq!(StructureMap::of_model(&sys, "m").root.children.len(), 0);
    }
}

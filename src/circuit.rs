//! A tile composition as a DAG, and the bytes that address it.
//!
//! The RDFa graph a paste can carry says which tiles it imports, in the order it
//! imported them — an ordered list, which is the degenerate DAG of a chain. A
//! circuit says the same thing with names and edges: nodes that each pick a tile
//! and, optionally, an artifact of that tile; edges that say which node feeds
//! which; and one node named as the output. The order a page renders them in is
//! then a property of the graph, not of where the lines happen to sit.
//!
//! The document is DAG-CBOR: `type: "tile-circuit"`, `version: "1"`, `nodes`,
//! `edges`, and optionally `input` and `output`. Canonicalising it (sorted keys,
//! no optional field written twice) gives one byte string per circuit, so
//! `cid()` is a CIDv1 with the dag-cbor codec over those bytes and two pastes
//! that mean the same thing carry the same address.
//!
//! ```json
//! {"type": "tile-circuit", "version": "1",
//!  "nodes": [{"id": "text", "tile": "org_tile"},
//!            {"id": "check", "tile": "sparql_query_tile", "target": "wasm",
//!             "input": "SELECT * WHERE { ?s ?p ?o }"}],
//!  "edges": [{"from": "text", "to": "check"}],
//!  "output": "check"}
//! ```
//!
//! A node is fed one string: its own `input`, else the result of its
//! `input_from` node (that tile's JSON fields, `html` excluded), else the
//! circuit's `input`, else the paste body. A node that names both `input` and
//! `input_from` is refused rather than guessed at. Edges are wiring: they order the render and say
//! what sits where in the drawing. `input_from` is the edge that also carries
//! data, and is checked as an edge, so a circuit whose data path loops is
//! refused as a cycle rather than run twice.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// The document ends at its JSON value. A paste posted through the API is stored
/// with the server's own provenance graph after the text it was given, and that
/// graph belongs to the paste rather than to the circuit — so markup after the
/// value is the paste's tail. Anything else after the value is still trailing
/// junk and still refused, because a document that stops meaning what it says
/// halfway through should not be half-read.
fn parse_document(text: &str) -> Result<Circuit, String> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<Circuit>();
    let circuit = stream
        .next()
        .ok_or_else(|| "the document is empty".to_string())?
        .map_err(|e| e.to_string())?;
    let rest = text[stream.byte_offset()..].trim();
    if !rest.is_empty() && !rest.starts_with('<') && !rest.starts_with("&lt;") {
        return Err(format!(
            "trailing characters after the document: {:.40}",
            rest
        ));
    }
    Ok(circuit)
}

/// The `type` a document has to carry to be read as a circuit — the same
/// discriminator spelling `/api/bundle` uses for its `dag-bundle`.
pub const CIRCUIT_TYPE: &str = "tile-circuit";

/// The schema this file implements. A circuit written for a later version is
/// refused rather than half-read.
pub const CIRCUIT_VERSION: &str = "1";

/// Multicodec for DAG-CBOR, the codec half of the CID.
const DAG_CBOR: u64 = 0x71;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Circuit {
    #[serde(default = "one")]
    pub version: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// What every root node is fed. Absent means the paste's own body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub edges: Vec<Edge>,
    /// The node whose result is the circuit's result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The plugin that addresses each node's artifact. Absent means the
    /// built-in `resolve`; naming another plugin replaces it without the
    /// circuit renderer learning a second way to resolve anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolver: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub tile: String,
    /// Which artifact of that tile: `native` or `wasm`. Absent is native, the
    /// same default a URL reference has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// A string this node is fed instead of the circuit's input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// The node whose result this node is fed. One, because a tile takes one
    /// string; a fan-in would have to choose a serialisation nothing has agreed
    /// on yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_from: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
}

fn one() -> String {
    CIRCUIT_VERSION.to_string()
}

impl Circuit {
    /// Read a paste body as a circuit.
    ///
    /// `None` means the body is not claiming to be one — an ordinary paste,
    /// which the RDFa path handles. `Some(Err(..))` means it claims to be one
    /// and is not: a paste that says `tile-circuit` and then fails to parse
    /// should be told why, rather than silently rendered as prose.
    pub fn from_paste(body: &str) -> Option<Result<Circuit, String>> {
        let trimmed = body.trim_start();
        if !trimmed.starts_with('{') || !body.contains(CIRCUIT_TYPE) {
            return None;
        }
        Some(
            parse_document(trimmed)
                .map_err(|e| format!("this paste says `{CIRCUIT_TYPE}` but does not parse: {e}"))
                .and_then(|c| c.validate().map(|_| c)),
        )
    }

    /// The checks that make the document a DAG a page can render: named nodes,
    /// edges that land on them, one output, no loops.
    pub fn validate(&self) -> Result<(), String> {
        if self.kind != CIRCUIT_TYPE {
            return Err(format!(
                "not a circuit: `type` is `{}`, expected `{}`",
                self.kind, CIRCUIT_TYPE
            ));
        }
        if self.version != CIRCUIT_VERSION {
            return Err(format!(
                "circuit version `{}` is not one this build reads (it reads `{}`)",
                self.version, CIRCUIT_VERSION
            ));
        }
        if self.nodes.is_empty() {
            return Err("a circuit with no nodes renders nothing".to_string());
        }
        if let Some(resolver) = &self.resolver {
            if resolver.trim().is_empty() {
                return Err(
                    "`resolver` names no plugin: leave it out to use `resolve`".to_string(),
                );
            }
        }
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for (i, node) in self.nodes.iter().enumerate() {
            if node.id.trim().is_empty() {
                return Err(format!("node #{} has no id", i + 1));
            }
            if node.tile.trim().is_empty() {
                return Err(format!("node `{}` names no tile", node.id));
            }
            if seen.insert(node.id.as_str(), i).is_some() {
                return Err(format!("two nodes are called `{}`", node.id));
            }
        }
        for edge in &self.edges {
            self.node(&edge.from)
                .ok_or_else(|| format!("edge starts at `{}`, which is no node", edge.from))?;
            self.node(&edge.to)
                .ok_or_else(|| format!("edge ends at `{}`, which is no node", edge.to))?;
            if edge.from == edge.to {
                return Err(format!("node `{}` is its own parent", edge.from));
            }
        }
        for node in &self.nodes {
            if node.input.is_some() && node.input_from.is_some() {
                return Err(format!(
                    "node `{}` has both `input` and `input_from`: one string in, one of them wins, and the document should say which",
                    node.id
                ));
            }
            if let Some(from) = &node.input_from {
                if self.node(from).is_none() {
                    return Err(format!(
                        "node `{}` reads from `{}`, which is no node",
                        node.id, from
                    ));
                }
                if from == &node.id {
                    return Err(format!("node `{}` reads from itself", node.id));
                }
            }
        }
        if let Some(output) = &self.output {
            if self.node(output).is_none() {
                return Err(format!("the output `{}` is no node", output));
            }
        }
        // Kahn's algorithm: if any node survives with work left, the edges that
        // never resolved are a loop, and naming one loop is more use than
        // saying "cyclic".
        if let Some(cycle) = self.cycle() {
            return Err(format!("a circuit is a DAG, and this one loops: {cycle}"));
        }
        Ok(())
    }

    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Every edge, structural and data, as `(from, to)` pairs — once each. A
    /// node that both draws an edge from a parent and reads that parent's
    /// result is wired once, not twice: the second mention would make the parent
    /// appear twice in the card head and order the node after itself.
    fn links(&self) -> Vec<(&str, &str)> {
        let mut links: Vec<(&str, &str)> =
            self.edges.iter().map(|e| (e.from.as_str(), e.to.as_str())).collect();
        for node in &self.nodes {
            if let Some(from) = &node.input_from {
                links.push((from.as_str(), node.id.as_str()));
            }
        }
        let mut seen: Vec<(&str, &str)> = Vec::with_capacity(links.len());
        links.retain(|link| {
            if seen.contains(link) {
                false
            } else {
                seen.push(*link);
                true
            }
        });
        links
    }

    /// One loop in the graph, written the way the page would draw it, or `None`
    /// when the graph is acyclic.
    pub fn cycle(&self) -> Option<String> {
        let links: Vec<(&str, &str)> = self.links();
        // Iterative DFS with an explicit path, so a deep circuit cannot take the
        // process's stack with it.
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            New,
            Open,
            Done,
        }
        let mut mark: HashMap<&str, Mark> =
            self.nodes.iter().map(|n| (n.id.as_str(), Mark::New)).collect();
        let mut path: Vec<&str> = Vec::new();

        for start in &self.nodes {
            if mark[start.id.as_str()] != Mark::New {
                continue;
            }
            // (node, index of the next successor to explore)
            let mut stack: Vec<(&str, usize)> = vec![(start.id.as_str(), 0)];
            path.push(start.id.as_str());
            mark.insert(start.id.as_str(), Mark::Open);
            while let Some((id, at)) = stack.pop() {
                let next: Vec<&str> = links
                    .iter()
                    .copied()
                    .filter(|(from, _)| *from == id)
                    .map(|(_, to)| to)
                    .collect();
                if at < next.len() {
                    stack.push((id, at + 1));
                    let to = next[at];
                    match mark.get(to).copied().unwrap_or(Mark::Done) {
                        Mark::Open => {
                            let from = path.iter().position(|p| *p == to).unwrap_or(0);
                            let mut loop_: Vec<&str> = path[from..].to_vec();
                            loop_.push(to);
                            return Some(loop_.join(" → "));
                        }
                        Mark::New => {
                            mark.insert(to, Mark::Open);
                            path.push(to);
                            stack.push((to, 0));
                        }
                        Mark::Done => {}
                    }
                } else {
                    mark.insert(id, Mark::Done);
                    path.pop();
                }
            }
        }
        None
    }

    /// The nodes in an order that respects every edge, ties broken by the order
    /// the document wrote them, so the page is deterministic.
    pub fn order(&self) -> Vec<&Node> {
        let links: Vec<(&str, &str)> = self.links();
        let pos = |id: &str| self.nodes.iter().position(|n| n.id == id).unwrap_or(usize::MAX);
        let mut waiting: HashMap<&str, usize> =
            self.nodes.iter().map(|n| (n.id.as_str(), 0)).collect();
        for (_, to) in links.iter().copied() {
            if let Some(w) = waiting.get_mut(to) {
                *w += 1;
            }
        }
        let mut ready: Vec<&str> = self
            .nodes
            .iter()
            .filter(|n| waiting[n.id.as_str()] == 0)
            .map(|n| n.id.as_str())
            .collect();
        let mut out: Vec<&Node> = Vec::with_capacity(self.nodes.len());
        while !ready.is_empty() {
            let id = ready.remove(0);
            if let Some(node) = self.node(id) {
                out.push(node);
            }
            for (from, to) in links.iter().copied() {
                if from != id {
                    continue;
                }
                if let Some(w) = waiting.get_mut(to) {
                    *w -= 1;
                    if *w == 0 {
                        let at = ready
                            .iter()
                            .position(|r| pos(r) > pos(to))
                            .unwrap_or(ready.len());
                        ready.insert(at, to);
                    }
                }
            }
        }
        // A validated circuit has no cycle, so this cannot drop nodes; a
        // validator bypassed by hand should still not lose one silently.
        if out.len() < self.nodes.len() {
            for node in &self.nodes {
                if !out.iter().any(|n| n.id == node.id) {
                    out.push(node);
                }
            }
        }
        out
    }

    /// The nodes that name `id` as a parent, structurally or as `input_from`.
    pub fn parents(&self, id: &str) -> Vec<&str> {
        let links: Vec<(&str, &str)> = self.links();
        links
            .into_iter()
            .filter(|(_, to)| *to == id)
            .map(|(from, _)| from)
            .collect()
    }

    /// The canonical DAG-CBOR bytes. Keys are sorted the way DAG-CBOR requires
    /// (length first, then bytes), absent optionals are absent, and nodes keep
    /// document order because an edge list that named them by index would not.
    pub fn to_dag_cbor(&self) -> Vec<u8> {
        use ciborium::value::Value;
        let mut nodes = Vec::new();
        for node in &self.nodes {
            let mut pairs: Vec<(&str, Value)> = vec![
                ("id", Value::Text(node.id.clone())),
                ("tile", Value::Text(node.tile.clone())),
            ];
            if let Some(input) = &node.input {
                pairs.push(("input", Value::Text(input.clone())));
            }
            if let Some(target) = &node.target {
                pairs.push(("target", Value::Text(target.clone())));
            }
            if let Some(from) = &node.input_from {
                pairs.push(("input_from", Value::Text(from.clone())));
            }
            nodes.push(canonical_map(pairs));
        }
        let mut edges = Vec::new();
        for edge in &self.edges {
            edges.push(canonical_map(vec![
                ("from", Value::Text(edge.from.clone())),
                ("to", Value::Text(edge.to.clone())),
            ]));
        }
        let mut pairs: Vec<(&str, Value)> = vec![
            ("type", Value::Text(self.kind.clone())),
            ("version", Value::Text(self.version.clone())),
            ("nodes", Value::Array(nodes)),
            ("edges", Value::Array(edges)),
        ];
        if let Some(input) = &self.input {
            pairs.push(("input", Value::Text(input.clone())));
        }
        if let Some(output) = &self.output {
            pairs.push(("output", Value::Text(output.clone())));
        }
        if let Some(resolver) = &self.resolver {
            pairs.push(("resolver", Value::Text(resolver.clone())));
        }
        let doc = canonical_map(pairs);
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&doc, &mut bytes).expect("a circuit is CBOR-serialisable");
        bytes
    }

    /// The content address of the canonical bytes: CIDv1, dag-cbor, sha2-256.
    pub fn cid(&self) -> String {
        let bytes = self.to_dag_cbor();
        let digest = Sha256::digest(&bytes);
        let mut raw = Vec::with_capacity(4 + digest.len());
        raw.push(0x01); // CIDv1
        raw.extend(varint(DAG_CBOR)); // 0x71, dag-cbor
        raw.push(0x12); // sha2-256
        raw.push(0x20); // 32 bytes
        raw.extend_from_slice(&digest);
        // Base32 lower, multibase-prefixed, is how a CIDv1 is written.
        format!("b{}", data_encoding::BASE32_NOPAD.encode(&raw).to_lowercase())
    }
}

/// A CBOR map whose keys are ordered the way canonical DAG-CBOR orders them:
/// by the length of the encoded key, then bytewise.
///
/// Every key in this schema is shorter than 24 bytes, so each one encodes with
/// the same one-byte header and sorting the strings by `(len, bytes)` is
/// exactly sorting the encodings.
fn canonical_map(pairs: Vec<(&str, ciborium::value::Value)>) -> ciborium::value::Value {
    let mut pairs = pairs;
    pairs.sort_by(|(a, _), (b, _)| (a.len(), a.as_bytes()).cmp(&(b.len(), b.as_bytes())));
    ciborium::value::Value::Map(
        pairs
            .into_iter()
            .map(|(k, v)| (ciborium::value::Value::Text(k.to_string()), v))
            .collect(),
    )
}

/// An unsigned varint, base-128, least significant group first — what a CID's
/// multicodec field is. Not CBOR's integer head: `0x71` is one byte here and
/// two there (`0x18 0x71`), and writing the CBOR form gives a well-formed
/// looking CID that `ipfs dag put` disagrees with.
pub(crate) fn varint(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push((n as u8) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIAMOND: &str = r#"{
      "type": "tile-circuit",
      "version": "1",
      "nodes": [
        {"id": "native", "tile": "org_tile"},
        {"id": "module", "tile": "org_tile", "target": "wasm"},
        {"id": "check", "tile": "sparql_query_tile", "target": "wasm",
         "input_from": "module"}
      ],
      "edges": [{"from": "native", "to": "check"}],
      "output": "check"
    }"#;

    #[test]
    fn a_pastes_own_provenance_graph_after_the_document_is_not_junk() {
        // What the API stores after a posted circuit: the server's escaped
        // RDFa describing the paste, which is the paste's tail, not the circuit.
        let stored = format!(
            "{DIAMOND}\n\n\n&lt;div typeof=\"erdfa:SheafSection\" about=\"#bafk0f\"&gt;\n  \
             &lt;meta property=\"dasl:type\" content=\"1\" /&gt;\n&lt;/div&gt;\n"
        );
        let circuit = parsed(&stored);
        assert_eq!(circuit.nodes.len(), 3);
        assert!(stored.contains("&lt;div"), "the tail is still there");
    }

    #[test]
    fn prose_after_the_document_is_still_refused() {
        let err = Circuit::from_paste(&format!("{DIAMOND}\n\nnot json at all"))
            .expect("still a circuit document")
            .expect_err("and still trailing junk");
        assert!(err.contains("trailing characters"), "{err}");
    }

    fn parsed(json: &str) -> Circuit {
        Circuit::from_paste(json)
            .expect("this paste claims to be a circuit")
            .expect("and is one")
    }

    fn refused(json: &str) -> String {
        Circuit::from_paste(json)
            .expect("this paste claims to be a circuit")
            .expect_err("and should be refused")
    }

    #[test]
    fn an_ordinary_paste_is_not_a_circuit_and_says_nothing() {
        assert!(Circuit::from_paste("* a heading\n\nsome prose").is_none());
        assert!(Circuit::from_paste(r#"{"type": "dag-bundle"}"#).is_none());
    }

    #[test]
    fn a_dag_orders_its_nodes_by_edges_not_by_lines() {
        let circuit = parsed(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "b", "tile": "sparql_query_tile"},
                          {"id": "a", "tile": "org_tile"}],
                "edges": [{"from": "a", "to": "b"}]}"#,
        );
        let order: Vec<&str> = circuit.order().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(order, vec!["a", "b"]);
        assert_eq!(circuit.parents("b"), vec!["a"]);
        assert!(circuit.parents("a").is_empty());
    }

    #[test]
    fn a_diamond_keeps_document_order_among_nodes_that_are_ready_together() {
        let circuit = parsed(DIAMOND);
        let order: Vec<&str> = circuit.order().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(order, vec!["native", "module", "check"]);
        assert_eq!(circuit.parents("check"), vec!["native", "module"]);
    }

    #[test]
    fn a_loop_is_refused_as_a_loop_not_as_a_generic_error() {
        let err = refused(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile"},
                          {"id": "b", "tile": "org_tile"}],
                "edges": [{"from": "a", "to": "b"}, {"from": "b", "to": "a"}]}"#,
        );
        assert!(err.contains("loops"), "{err}");
        assert!(err.contains("a → b → a"), "{err}");
    }

    #[test]
    fn naming_a_resolver_addresses_a_different_document() {
        let plain = parsed(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile"}]}"#,
        );
        let swapped = parsed(
            r#"{"type": "tile-circuit", "version": "1", "resolver": "resolve-remote",
                "nodes": [{"id": "a", "tile": "org_tile"}]}"#,
        );
        // Which resolver addresses the artifacts is part of the request, so it
        // is part of the document, so it is part of the address.
        assert_ne!(plain.cid(), swapped.cid());
        let bytes = String::from_utf8_lossy(&swapped.to_dag_cbor()).to_string();
        assert!(bytes.contains("resolve-remote"));
    }

    #[test]
    fn a_resolver_name_that_names_nothing_is_refused() {
        let err = Circuit::from_paste(
            r#"{"type": "tile-circuit", "version": "1", "resolver": " ",
                "nodes": [{"id": "a", "tile": "org_tile"}]}"#,
        )
        .unwrap()
        .unwrap_err();
        assert!(err.contains("names no plugin"), "{err}");
    }

    #[test]
    fn one_parent_reached_by_an_edge_and_by_input_from_is_wired_once() {
        let circuit = parsed(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile"},
                          {"id": "b", "tile": "org_tile", "input_from": "a"}],
                "edges": [{"from": "a", "to": "b"}]}"#,
        );
        assert_eq!(circuit.parents("b"), vec!["a"]);
        let order: Vec<&str> = circuit.order().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(order, vec!["a", "b"]);
    }

    #[test]
    fn a_data_path_that_loops_is_a_cycle_too() {
        // No structural edge at all: only `input_from` closes the loop, and it
        // still has to be refused, because the second node would wait on the
        // first node's result.
        let err = refused(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile", "input_from": "b"},
                          {"id": "b", "tile": "org_tile", "input_from": "a"}]}"#,
        );
        assert!(err.contains("loops"), "{err}");
    }

    #[test]
    fn edges_and_input_from_have_to_land_on_nodes() {
        assert!(refused(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile"}],
                "edges": [{"from": "a", "to": "ghost"}]}"#
        )
        .contains("no node"));
        assert!(refused(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile", "input_from": "ghost"}]}"#
        )
        .contains("no node"));
        assert!(refused(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile"}], "output": "ghost"}"#
        )
        .contains("no node"));
    }

    #[test]
    fn a_node_with_two_sources_of_input_is_refused() {
        let err = refused(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile"},
                          {"id": "b", "tile": "org_tile", "input": "x",
                           "input_from": "a"}]}"#,
        );
        assert!(err.contains("both `input` and `input_from`"), "{err}");
    }

    #[test]
    fn two_nodes_with_one_name_are_refused_rather_than_merged() {
        let err = refused(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile"},
                          {"id": "a", "tile": "org_tile"}]}"#,
        );
        assert!(err.contains("two nodes are called `a`"), "{err}");
    }

    #[test]
    fn a_version_this_build_does_not_read_is_refused_by_number() {
        let err = refused(
            r#"{"type": "tile-circuit", "version": "2",
                "nodes": [{"id": "a", "tile": "org_tile"}]}"#,
        );
        assert!(err.contains("version `2`"), "{err}");
    }

    #[test]
    fn the_canonical_bytes_sort_their_keys_and_skip_absent_fields() {
        let circuit = parsed(
            r#"{"type": "tile-circuit", "version": "1",
                "nodes": [{"id": "a", "tile": "org_tile"}]}"#,
        );
        let bytes = circuit.to_dag_cbor();
        // Map of 4 keys, then in canonical order: "type" (4), "edges" (5),
        // "nodes" (5), "version" (7).
        let text = String::from_utf8_lossy(&bytes);
        let keys: Vec<&str> = ["type", "edges", "nodes", "version"]
            .into_iter()
            .collect();
        let mut at = 0usize;
        for key in keys {
            let found = text[at..].find(key).map(|i| at + i).expect("key present");
            assert!(found >= at, "{key} out of order");
            at = found;
        }
        assert!(!text.contains("input"), "no absent field may be written");
        assert!(!text.contains("output"), "no absent field may be written");
        // A node's own keys are canonical too: id (2), tile (4).
        let node = text.find("id").unwrap();
        assert!(text[node..].find("tile").is_some());
    }

    #[test]
    fn the_same_circuit_carries_the_same_address_and_a_different_target_does_not() {
        let a = parsed(DIAMOND);
        let b = parsed(DIAMOND);
        assert_eq!(a.cid(), b.cid());
        // CIDv1, dag-cbor, sha2-256 always reads as `bafyrei…`: the four header
        // bytes are fixed, so anything else is a mis-encoded header.
        assert!(a.cid().starts_with("bafyrei"), "{}", a.cid());
        assert_eq!(a.cid().len(), 59, "{}", a.cid());

        let native = parsed(&DIAMOND.replace(r#""target": "wasm""#, r#""target": "native""#));
        assert_ne!(a.cid(), native.cid());
    }

    #[test]
    fn the_document_round_trips_through_its_canonical_form() {
        let circuit = parsed(DIAMOND);
        let bytes = circuit.to_dag_cbor();
        let back: ciborium::value::Value =
            ciborium::de::from_reader(bytes.as_slice()).expect("canonical bytes parse");
        let json = serde_json::to_value(&circuit).unwrap();
        // Every node and edge survives, in order.
        let ciborium::value::Value::Map(pairs) = back else {
            panic!("a circuit is a map");
        };
        let nodes = pairs
            .iter()
            .find(|(k, _)| k.as_text() == Some("nodes"))
            .map(|(_, v)| v)
            .expect("nodes are written");
        assert_eq!(nodes.as_array().unwrap().len(), 3);
        assert_eq!(json["nodes"].as_array().unwrap().len(), 3);
    }
}

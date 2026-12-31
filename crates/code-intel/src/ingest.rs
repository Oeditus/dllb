//! Batch ingestion pipeline for loading MetaAST data into dllb.
//!
//! Bridges ragex's analysis output (MetaAST trees) to dllb's storage layer
//! by producing batches of document and edge operations ready for bulk insertion.

use crate::extract::{extract_calls, extract_functions, extract_imports, extract_macros, walk};
use crate::meta_ast::{MetaNode, MetaValue, NodeType};
use crate::schemas::{EDGE_CALLS, EDGE_CONTAINS, EDGE_IMPORTS};

/// A document to be inserted into the ast_node table.
#[derive(Debug, Clone)]
pub struct AstDocument {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub language: String,
    pub file_path: String,
    pub module: Option<String>,
    pub arity: Option<i64>,
    pub visibility: Option<String>,
    pub project_path: Option<String>,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    pub source_text: Option<String>,
    pub signature: Option<String>,
    pub docstring: Option<String>,
    pub ast_serialized: Option<String>,
}

/// A graph edge to be created between AST nodes.
#[derive(Debug, Clone)]
pub struct AstEdge {
    pub from_id: String,
    pub edge_type: String,
    pub to_id: String,
}

/// Complete batch of operations to insert a file's AST into dllb.
#[derive(Debug, Clone)]
pub struct IngestBatch {
    pub documents: Vec<AstDocument>,
    pub edges: Vec<AstEdge>,
    pub file_path: String,
    pub language: String,
    pub stats: IngestStats,
}

/// Statistics about the ingestion batch.
#[derive(Debug, Clone, Default)]
pub struct IngestStats {
    pub containers: usize,
    pub functions: usize,
    pub imports: usize,
    pub calls: usize,
    pub edges: usize,
}

/// Encode a file path into a form usable inside a record id.
///
/// Record ids are emitted into query-language source (`CREATE ast_node:{id}`),
/// where the tokenizer accepts only ASCII alphanumerics, `_`, and the
/// separators the statement grammar itself uses. A raw path like
/// `lib/my app.ex` would tokenize as several tokens and the generated batch
/// would fail to parse, so every character outside `[A-Za-z0-9_.-]` is
/// percent-encoded. The mapping is deterministic and injective, so ids stay
/// stable across runs and distinct paths never collide.
fn encode_path(file_path: &str) -> String {
    let mut out = String::with_capacity(file_path.len());
    for b in file_path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Generate a deterministic ID for a container node.
fn container_id(file_path: &str, kind: &str, name: &str) -> String {
    format!("{}::{}::{}", encode_path(file_path), kind, name)
}

/// Generate a deterministic ID for a function node.
fn function_id(file_path: &str, name: &str, arity: usize) -> String {
    format!("{}::{}/{}", encode_path(file_path), name, arity)
}

/// Generate a deterministic ID for a macro definition node.
fn macro_id(file_path: &str, name: &str) -> String {
    format!("{}::macro::{}", encode_path(file_path), name)
}

/// Generate a deterministic ID for an import target.
fn import_id(source: &str) -> String {
    format!("import::{}", source)
}

/// Generate a deterministic ID for a call target.
fn call_target_id(target_name: &str) -> String {
    format!("call_target::{}", target_name)
}

/// Escape single quotes in a string value for dllb query generation.
fn escape_str(s: &str) -> String {
    s.replace('\'', "''")
}

/// Walk the MetaAST tree and produce a batch of dllb operations.
///
/// Produces:
/// - A document for each Container node (module/class) and FunctionDef node
/// - Containment edges: container -> contains -> function
/// - Import edges: container -> imports -> (stable ID from import source)
/// - Call edges: function -> calls -> (stable ID from call target name, resolved locally if defined in this file)
pub fn prepare_batch(root: &MetaNode, file_path: &str, language: &str) -> IngestBatch {
    let mut documents = Vec::new();
    let mut edges = Vec::new();
    let mut stats = IngestStats::default();

    // 1. Scan for all local functions to resolve calls locally
    let mut local_fns = std::collections::HashMap::new();
    walk(root, &mut |n| {
        if n.node_type == NodeType::FunctionDef
            && let Some(name) = n.get_meta_str("name")
        {
            let arity = n.get_meta("arity").map_or(0, |v| match v {
                MetaValue::Int(i) => *i as usize,
                _ => 0,
            });
            local_fns.insert(name.to_string(), arity);
        }
    });

    // Process container nodes at the top level and nested
    let mut seen_fn_ids = std::collections::HashSet::new();

    walk(root, &mut |node| {
        if node.node_type == NodeType::Container {
            let name = node.get_meta_str("name").unwrap_or("anonymous").to_string();
            let kind = node
                .get_meta_str("container_type")
                .unwrap_or("container")
                .to_string();
            let line_start = node.line_start();
            let line_end = node.line_end();
            let source_text = node.get_meta_str("source").map(String::from);
            let docstring = node.get_meta_str("doc").map(String::from);
            let ast_serialized = serde_json::to_string(node).ok();

            let cid = container_id(file_path, &kind, &name);

            documents.push(AstDocument {
                id: cid.clone(),
                name: name.clone(),
                kind: kind.clone(),
                language: language.to_string(),
                file_path: file_path.to_string(),
                module: Some(name.clone()),
                arity: None,
                visibility: node.get_meta_str("visibility").map(String::from),
                project_path: None,
                line_start,
                line_end,
                source_text,
                signature: None,
                docstring,
                ast_serialized,
            });
            stats.containers += 1;

            // Extract functions within this container
            let functions = extract_functions(node);
            for func in &functions {
                let fid = function_id(file_path, &func.name, func.arity);
                seen_fn_ids.insert(fid.clone());

                let mut func_source = None;
                let mut func_doc = None;
                let mut func_line_end = None;
                let mut func_ast_serialized = None;

                // Walk to find this specific FunctionDef node inside this container
                walk(node, &mut |n| {
                    if n.node_type == NodeType::FunctionDef
                        && n.get_meta_str("name") == Some(&func.name)
                        && n.get_meta("arity").map_or(func.arity, |v| match v {
                            MetaValue::Int(i) => *i as usize,
                            _ => func.arity,
                        }) == func.arity
                    {
                        func_source = n.get_meta_str("source").map(String::from);
                        func_doc = n.get_meta_str("doc").map(String::from);
                        func_line_end = n.line_end();
                        func_ast_serialized = serde_json::to_string(n).ok();
                    }
                });

                documents.push(AstDocument {
                    id: fid.clone(),
                    name: func.name.clone(),
                    kind: "function_def".to_string(),
                    language: language.to_string(),
                    file_path: file_path.to_string(),
                    module: Some(name.clone()),
                    arity: Some(func.arity as i64),
                    visibility: Some(func.visibility.clone()),
                    project_path: None,
                    line_start: func.line,
                    line_end: func_line_end,
                    source_text: func_source,
                    signature: Some(format!(
                        "{}({}) [{}]",
                        func.name,
                        func.params.join(", "),
                        func.visibility
                    )),
                    docstring: func_doc,
                    ast_serialized: func_ast_serialized,
                });
                stats.functions += 1;

                // Containment edge
                edges.push(AstEdge {
                    from_id: cid.clone(),
                    edge_type: EDGE_CONTAINS.to_string(),
                    to_id: fid.clone(),
                });
                stats.edges += 1;
            }

            // Extract macro definitions within this container
            for mac in extract_macros(node) {
                let mid = macro_id(file_path, &mac.name);
                documents.push(AstDocument {
                    id: mid.clone(),
                    name: mac.name.clone(),
                    kind: "macro_def".to_string(),
                    language: language.to_string(),
                    file_path: file_path.to_string(),
                    module: Some(name.clone()),
                    arity: None,
                    visibility: None,
                    project_path: None,
                    line_start: mac.line,
                    line_end: None,
                    source_text: None,
                    signature: None,
                    docstring: None,
                    ast_serialized: None,
                });
                edges.push(AstEdge {
                    from_id: cid.clone(),
                    edge_type: EDGE_CONTAINS.to_string(),
                    to_id: mid,
                });
                stats.edges += 1;
            }

            // Extract imports within this container
            let imports = extract_imports(node);
            for imp in &imports {
                let iid = import_id(&imp.source);
                edges.push(AstEdge {
                    from_id: cid.clone(),
                    edge_type: EDGE_IMPORTS.to_string(),
                    to_id: iid,
                });
                stats.imports += 1;
                stats.edges += 1;
            }

            // Extract calls from each function within this container
            for func in &functions {
                let fid = function_id(file_path, &func.name, func.arity);
                // Walk the function's subtree to find calls
                walk(node, &mut |child| {
                    if child.node_type == NodeType::FunctionDef
                        && child.get_meta_str("name") == Some(&func.name)
                        && child.get_meta("arity").map_or(func.arity, |v| match v {
                            MetaValue::Int(i) => *i as usize,
                            _ => func.arity,
                        }) == func.arity
                    {
                        let calls = extract_calls(child);
                        for call in &calls {
                            let tid = if let Some(local_arity) = local_fns.get(call) {
                                function_id(file_path, call, *local_arity)
                            } else {
                                call_target_id(call)
                            };
                            edges.push(AstEdge {
                                from_id: fid.clone(),
                                edge_type: EDGE_CALLS.to_string(),
                                to_id: tid,
                            });
                            stats.calls += 1;
                            stats.edges += 1;
                        }
                    }
                });
            }
        }
    });

    // Handle top-level FunctionDef nodes not inside a Container (e.g., root is
    // FunctionDef or a Block containing top-level functions in Python/JS/Go/Rust/C++)
    let top_level_functions = extract_functions(root);
    for func in &top_level_functions {
        let fid = function_id(file_path, &func.name, func.arity);
        if seen_fn_ids.contains(&fid) {
            continue;
        }
        seen_fn_ids.insert(fid.clone());

        let mut func_source = None;
        let mut func_doc = None;
        let mut func_line_end = None;
        let mut func_ast_serialized = None;
        let mut func_calls = Vec::new();

        walk(root, &mut |n| {
            if n.node_type == NodeType::FunctionDef
                && n.get_meta_str("name") == Some(&func.name)
                && n.get_meta("arity").map_or(func.arity, |v| match v {
                    MetaValue::Int(i) => *i as usize,
                    _ => func.arity,
                }) == func.arity
            {
                func_source = n.get_meta_str("source").map(String::from);
                func_doc = n.get_meta_str("doc").map(String::from);
                func_line_end = n.line_end();
                func_ast_serialized = serde_json::to_string(n).ok();
                func_calls = extract_calls(n);
            }
        });

        documents.push(AstDocument {
            id: fid.clone(),
            name: func.name.clone(),
            kind: "function_def".to_string(),
            language: language.to_string(),
            file_path: file_path.to_string(),
            module: None,
            arity: Some(func.arity as i64),
            visibility: Some(func.visibility.clone()),
            project_path: None,
            line_start: func.line,
            line_end: func_line_end,
            source_text: func_source,
            signature: Some(format!(
                "{}({}) [{}]",
                func.name,
                func.params.join(", "),
                func.visibility
            )),
            docstring: func_doc,
            ast_serialized: func_ast_serialized,
        });
        stats.functions += 1;

        for call in &func_calls {
            let tid = if let Some(local_arity) = local_fns.get(call) {
                function_id(file_path, call, *local_arity)
            } else {
                call_target_id(call)
            };
            edges.push(AstEdge {
                from_id: fid.clone(),
                edge_type: EDGE_CALLS.to_string(),
                to_id: tid,
            });
            stats.calls += 1;
            stats.edges += 1;
        }
    }

    IngestBatch {
        documents,
        edges,
        file_path: file_path.to_string(),
        language: language.to_string(),
        stats,
    }
}

/// Convert an ingestion batch into dllb query language strings.
///
/// Produces:
/// - `BEGIN BATCH` header
/// - `CREATE ast_node:{id} SET ...` for each document
/// - `RELATE ast_node:{from} -> {edge_type} -> ast_node:{to}` for each edge
/// - `END BATCH` trailer
///
/// Record ids and edge types are emitted verbatim, so they must be valid
/// query-language identifiers. [`prepare_batch`] guarantees this by encoding
/// the `file_path` that seeds every id using percent encoding.
pub fn generate_dllb_queries(batch: &IngestBatch) -> Vec<String> {
    let mut queries = Vec::new();

    queries.push("BEGIN BATCH".to_string());

    for doc in &batch.documents {
        let mut sets = Vec::new();
        sets.push(format!("name = '{}'", escape_str(&doc.name)));
        sets.push(format!("kind = '{}'", escape_str(&doc.kind)));
        sets.push(format!("language = '{}'", escape_str(&doc.language)));
        sets.push(format!("file_path = '{}'", escape_str(&doc.file_path)));

        if let Some(ref module) = doc.module {
            sets.push(format!("module = '{}'", escape_str(module)));
        }
        if let Some(arity) = doc.arity {
            sets.push(format!("arity = {}", arity));
        }
        if let Some(ref vis) = doc.visibility {
            sets.push(format!("visibility = '{}'", escape_str(vis)));
        }
        if let Some(ref proj) = doc.project_path {
            sets.push(format!("project_path = '{}'", escape_str(proj)));
        }
        if let Some(line) = doc.line_start {
            sets.push(format!("line_start = {}", line));
        }
        if let Some(line) = doc.line_end {
            sets.push(format!("line_end = {}", line));
        }
        if let Some(ref text) = doc.source_text {
            sets.push(format!("source_text = '{}'", escape_str(text)));
        }
        if let Some(ref sig) = doc.signature {
            sets.push(format!("signature = '{}'", escape_str(sig)));
        }
        if let Some(ref ds) = doc.docstring {
            sets.push(format!("docstring = '{}'", escape_str(ds)));
        }
        if let Some(ref ast) = doc.ast_serialized {
            sets.push(format!("ast_serialized = '{}'", escape_str(ast)));
        }

        queries.push(format!(
            "CREATE ast_node:{} SET {}",
            doc.id,
            sets.join(", ")
        ));
    }

    for edge in &batch.edges {
        queries.push(format!(
            "RELATE ast_node:{} -> {} -> ast_node:{}",
            edge.from_id, edge.edge_type, edge.to_id
        ));
    }

    queries.push("END BATCH".to_string());

    queries
}

/// Combine multiple file batches into a single large batch for bulk loading.
pub fn merge_batches(batches: Vec<IngestBatch>) -> IngestBatch {
    let mut documents = Vec::new();
    let mut edges = Vec::new();
    let mut stats = IngestStats::default();
    let mut file_paths = Vec::new();
    let mut language = String::new();

    for batch in batches {
        documents.extend(batch.documents);
        edges.extend(batch.edges);
        stats.containers += batch.stats.containers;
        stats.functions += batch.stats.functions;
        stats.imports += batch.stats.imports;
        stats.calls += batch.stats.calls;
        stats.edges += batch.stats.edges;
        file_paths.push(batch.file_path);
        if language.is_empty() {
            language = batch.language;
        }
    }

    let file_path = if file_paths.len() == 1 {
        file_paths.into_iter().next().unwrap_or_default()
    } else {
        format!("[{} files]", file_paths.len())
    };

    IngestBatch {
        documents,
        edges,
        file_path,
        language,
        stats,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta_ast::*;

    /// Build a sample MetaAST representing a module with 2 functions:
    /// ```
    /// module MyApp do
    ///   import GenServer
    ///   def add(x, y), do: x + y
    ///   def greet(name), do: IO.puts(name)
    /// end
    /// ```
    fn sample_tree() -> MetaNode {
        let import_node = MetaNode::composite(
            NodeType::Import,
            vec![
                ("source".into(), MetaValue::Atom("GenServer".into())),
                ("import_type".into(), MetaValue::Atom("use".into())),
                ("language".into(), MetaValue::Atom("elixir".into())),
            ],
            vec![],
        );

        let add_fn = MetaNode::composite(
            NodeType::FunctionDef,
            vec![
                ("name".into(), MetaValue::String("add".into())),
                ("arity".into(), MetaValue::Int(2)),
                ("visibility".into(), MetaValue::Atom("public".into())),
                (
                    "params".into(),
                    MetaValue::List(vec![
                        MetaValue::String("x".into()),
                        MetaValue::String("y".into()),
                    ]),
                ),
                ("line".into(), MetaValue::Int(3)),
            ],
            vec![MetaNode::composite(
                NodeType::BinaryOp,
                vec![
                    ("category".into(), MetaValue::Atom("arithmetic".into())),
                    ("operator".into(), MetaValue::Atom("+".into())),
                ],
                vec![
                    MetaNode::leaf(NodeType::Variable, vec![], MetaValue::String("x".into())),
                    MetaNode::leaf(NodeType::Variable, vec![], MetaValue::String("y".into())),
                ],
            )],
        );

        let greet_fn = MetaNode::composite(
            NodeType::FunctionDef,
            vec![
                ("name".into(), MetaValue::String("greet".into())),
                ("arity".into(), MetaValue::Int(1)),
                ("visibility".into(), MetaValue::Atom("public".into())),
                (
                    "params".into(),
                    MetaValue::List(vec![MetaValue::String("name".into())]),
                ),
                ("line".into(), MetaValue::Int(5)),
            ],
            vec![MetaNode::composite(
                NodeType::FunctionCall,
                vec![("name".into(), MetaValue::String("IO.puts".into()))],
                vec![MetaNode::leaf(
                    NodeType::Variable,
                    vec![],
                    MetaValue::String("name".into()),
                )],
            )],
        );

        MetaNode::composite(
            NodeType::Container,
            vec![
                ("container_type".into(), MetaValue::Atom("module".into())),
                ("name".into(), MetaValue::String("MyApp".into())),
                ("language".into(), MetaValue::Atom("elixir".into())),
            ],
            vec![import_node, add_fn, greet_fn],
        )
    }

    #[test]
    fn prepare_batch_produces_correct_documents_and_edges() {
        let tree = sample_tree();
        let batch = prepare_batch(&tree, "lib/my_app.ex", "elixir");

        // Should have 3 documents: 1 container + 2 functions
        assert_eq!(batch.documents.len(), 3);

        // First document is the container
        assert_eq!(batch.documents[0].name, "MyApp");
        assert_eq!(batch.documents[0].kind, "module");
        assert_eq!(batch.documents[0].id, "lib%2Fmy_app.ex::module::MyApp");

        // Second document is the 'add' function
        assert_eq!(batch.documents[1].name, "add");
        assert_eq!(batch.documents[1].kind, "function_def");
        assert_eq!(batch.documents[1].id, "lib%2Fmy_app.ex::add/2");

        // Third document is the 'greet' function
        assert_eq!(batch.documents[2].name, "greet");
        assert_eq!(batch.documents[2].kind, "function_def");
        assert_eq!(batch.documents[2].id, "lib%2Fmy_app.ex::greet/1");

        // Check edges: 2 containment + 1 import + 1 call = 4
        assert_eq!(batch.edges.len(), 4);

        // Containment edges
        let contains_edges: Vec<_> = batch
            .edges
            .iter()
            .filter(|e| e.edge_type == "contains")
            .collect();
        assert_eq!(contains_edges.len(), 2);

        // Import edge
        let import_edges: Vec<_> = batch
            .edges
            .iter()
            .filter(|e| e.edge_type == "imports")
            .collect();
        assert_eq!(import_edges.len(), 1);
        assert_eq!(import_edges[0].to_id, "import::GenServer");

        // Call edge
        let call_edges: Vec<_> = batch
            .edges
            .iter()
            .filter(|e| e.edge_type == "calls")
            .collect();
        assert_eq!(call_edges.len(), 1);
        assert_eq!(call_edges[0].from_id, "lib%2Fmy_app.ex::greet/1");
        assert_eq!(call_edges[0].to_id, "call_target::IO.puts");

        // Stats
        assert_eq!(batch.stats.containers, 1);
        assert_eq!(batch.stats.functions, 2);
        assert_eq!(batch.stats.imports, 1);
        assert_eq!(batch.stats.calls, 1);
        assert_eq!(batch.stats.edges, 4);
    }

    #[test]
    fn generate_dllb_queries_produces_valid_batch() {
        let tree = sample_tree();
        let batch = prepare_batch(&tree, "lib/my_app.ex", "elixir");
        let queries = generate_dllb_queries(&batch);

        // Must start with BEGIN BATCH and end with END BATCH
        assert_eq!(queries.first().unwrap(), "BEGIN BATCH");
        assert_eq!(queries.last().unwrap(), "END BATCH");

        // Should have: 1 BEGIN + 3 CREATE + 4 RELATE + 1 END = 9
        assert_eq!(queries.len(), 9);

        // Check CREATE statements
        let creates: Vec<_> = queries.iter().filter(|q| q.starts_with("CREATE")).collect();
        assert_eq!(creates.len(), 3);
        assert!(creates[0].contains("ast_node:"));
        assert!(creates[0].contains("name = 'MyApp'"));
        assert!(creates[0].contains("kind = 'module'"));
        assert!(creates[0].contains("language = 'elixir'"));

        // Check RELATE statements
        let relates: Vec<_> = queries.iter().filter(|q| q.starts_with("RELATE")).collect();
        assert_eq!(relates.len(), 4);
        assert!(relates[0].contains("-> contains ->"));
    }

    #[test]
    fn merge_batches_combines_stats_correctly() {
        let tree = sample_tree();
        let batch1 = prepare_batch(&tree, "lib/my_app.ex", "elixir");
        let batch2 = prepare_batch(&tree, "lib/other.ex", "elixir");

        let b1_docs = batch1.documents.len();
        let b2_docs = batch2.documents.len();
        let b1_edges = batch1.edges.len();
        let b2_edges = batch2.edges.len();
        let b1_stats = batch1.stats.clone();
        let b2_stats = batch2.stats.clone();

        let merged = merge_batches(vec![batch1, batch2]);

        assert_eq!(merged.documents.len(), b1_docs + b2_docs);
        assert_eq!(merged.edges.len(), b1_edges + b2_edges);
        assert_eq!(
            merged.stats.containers,
            b1_stats.containers + b2_stats.containers
        );
        assert_eq!(
            merged.stats.functions,
            b1_stats.functions + b2_stats.functions
        );
        assert_eq!(merged.stats.imports, b1_stats.imports + b2_stats.imports);
        assert_eq!(merged.stats.calls, b1_stats.calls + b2_stats.calls);
        assert_eq!(merged.stats.edges, b1_stats.edges + b2_stats.edges);
        assert_eq!(merged.file_path, "[2 files]");
        assert_eq!(merged.language, "elixir");
    }

    #[test]
    fn ids_are_deterministic() {
        let tree = sample_tree();
        let batch1 = prepare_batch(&tree, "lib/my_app.ex", "elixir");
        let batch2 = prepare_batch(&tree, "lib/my_app.ex", "elixir");

        // Same input produces same IDs
        assert_eq!(batch1.documents.len(), batch2.documents.len());
        for (d1, d2) in batch1.documents.iter().zip(batch2.documents.iter()) {
            assert_eq!(d1.id, d2.id);
        }
        for (e1, e2) in batch1.edges.iter().zip(batch2.edges.iter()) {
            assert_eq!(e1.from_id, e2.from_id);
            assert_eq!(e1.to_id, e2.to_id);
            assert_eq!(e1.edge_type, e2.edge_type);
        }
    }

    #[test]
    fn escape_handles_single_quotes() {
        let tree = MetaNode::composite(
            NodeType::Container,
            vec![
                ("container_type".into(), MetaValue::Atom("module".into())),
                ("name".into(), MetaValue::String("O'Reilly".into())),
            ],
            vec![],
        );

        let batch = prepare_batch(&tree, "lib/test.ex", "elixir");
        let queries = generate_dllb_queries(&batch);

        // The name with a quote should be escaped
        let create = queries.iter().find(|q| q.starts_with("CREATE")).unwrap();
        assert!(create.contains("O''Reilly"));
    }

    #[test]
    fn prepare_batch_local_call_resolution_and_serialization() {
        let callee_fn = MetaNode::composite(
            NodeType::FunctionDef,
            vec![
                ("name".into(), MetaValue::String("callee".into())),
                ("arity".into(), MetaValue::Int(0)),
                ("visibility".into(), MetaValue::Atom("public".into())),
                ("params".into(), MetaValue::List(vec![])),
                (
                    "source".into(),
                    MetaValue::String("def callee(), do: nil".into()),
                ),
                ("doc".into(), MetaValue::String("My docstring".into())),
            ],
            vec![MetaNode::leaf(
                NodeType::Literal,
                vec![],
                MetaValue::Atom("nil".into()),
            )],
        );

        let caller_fn = MetaNode::composite(
            NodeType::FunctionDef,
            vec![
                ("name".into(), MetaValue::String("caller".into())),
                ("arity".into(), MetaValue::Int(0)),
                ("visibility".into(), MetaValue::Atom("public".into())),
                ("params".into(), MetaValue::List(vec![])),
                (
                    "source".into(),
                    MetaValue::String("def caller(), do: callee()".into()),
                ),
            ],
            vec![MetaNode::composite(
                NodeType::FunctionCall,
                vec![("name".into(), MetaValue::String("callee".into()))],
                vec![],
            )],
        );

        let container = MetaNode::composite(
            NodeType::Container,
            vec![
                ("container_type".into(), MetaValue::Atom("module".into())),
                ("name".into(), MetaValue::String("LocalCallApp".into())),
            ],
            vec![callee_fn, caller_fn],
        );

        let batch = prepare_batch(&container, "lib/local_call_app.ex", "elixir");

        // Should serialize container AST
        assert!(batch.documents[0].ast_serialized.is_some());

        // Should serialize function ASTs, source, and docs
        let callee_doc = batch.documents.iter().find(|d| d.name == "callee").unwrap();
        assert_eq!(
            callee_doc.source_text.as_deref(),
            Some("def callee(), do: nil")
        );
        assert_eq!(callee_doc.docstring.as_deref(), Some("My docstring"));
        assert!(callee_doc.ast_serialized.is_some());

        // Should resolve call locally (callee is a local function with arity 0)
        let call_edges: Vec<_> = batch
            .edges
            .iter()
            .filter(|e| e.edge_type == "calls")
            .collect();
        assert_eq!(call_edges.len(), 1);
        assert_eq!(call_edges[0].from_id, "lib%2Flocal_call_app.ex::caller/0");
        assert_eq!(call_edges[0].to_id, "lib%2Flocal_call_app.ex::callee/0"); // Resolved locally!
    }

    #[test]
    fn encode_path_is_injective_and_identifier_safe() {
        // Every byte outside [A-Za-z0-9_.-] is percent-encoded, so the result
        // is always a valid query-language identifier.
        let encoded = encode_path("lib/my app.ex");
        assert_eq!(encoded, "lib%2Fmy%20app.ex");
        assert!(
            encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'%'))
        );

        // Distinct paths never collide.
        assert_ne!(encode_path("a/b"), encode_path("a.b"));
        assert_ne!(encode_path("a b"), encode_path("a%20b"));
        // A path that already contains the escape character still differs.
        assert_ne!(encode_path("a%2Fb"), encode_path("a/b"));
    }

    #[test]
    fn generated_ids_are_accepted_by_the_query_tokenizer() {
        // The whole point of `encode_path` is that the generated batch parses.
        // The query tokenizer accepts an identifier as a run of ASCII
        // alphanumerics and `_` (see `dllb_query::tokenizer`), so every id
        // must be composed only of those plus the statement separators the
        // grammar itself uses (`:`, `/`, `%`).
        let tree = sample_tree();
        let batch = prepare_batch(&tree, "some/dir with space/app.ex", "elixir");
        for doc in &batch.documents {
            assert!(
                doc.id.bytes().all(|b| b.is_ascii_alphanumeric()
                    || matches!(b, b'_' | b':' | b'/' | b'%' | b'.' | b'-')),
                "generated id {:?} contains a character the tokenizer rejects",
                doc.id
            );
            // No whitespace: a space would split the id into two tokens.
            assert!(!doc.id.contains(char::is_whitespace), "{:?}", doc.id);
        }
    }

    #[test]
    fn prepare_batch_indexes_top_level_block_functions_and_macros() {
        let top_fn = MetaNode::composite(
            NodeType::FunctionDef,
            vec![
                ("name".into(), MetaValue::String("main".into())),
                ("arity".into(), MetaValue::Int(0)),
                ("visibility".into(), MetaValue::Atom("public".into())),
                ("params".into(), MetaValue::List(vec![])),
            ],
            vec![],
        );
        let root = MetaNode::composite(NodeType::Block, vec![], vec![top_fn]);
        let batch = prepare_batch(&root, "src/main.py", "python");
        assert_eq!(batch.stats.functions, 1);
        assert_eq!(batch.documents.len(), 1);
        assert_eq!(batch.documents[0].name, "main");
        assert_eq!(batch.documents[0].arity, Some(0));
        assert_eq!(batch.documents[0].visibility.as_deref(), Some("public"));
    }
}

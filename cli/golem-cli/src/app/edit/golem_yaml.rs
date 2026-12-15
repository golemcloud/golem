// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::app::edit::text::{TextEdit, apply_edits};
use anyhow::{Context, anyhow};
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;
use tree_sitter::{Node, Parser, Tree};

static IDEA_SCHEMA_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?P<prefix>\s*#\s*\$schema:\s*https://schema\.golem\.cloud/app/golem/)[^/\s]+(?P<suffix>/golem\.schema\.json\s*)$",
    )
    .unwrap()
});

static YAML_LANGUAGE_SERVER_SCHEMA_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?P<prefix>\s*#\s*yaml-language-server:\s*\$schema\s*=\s*https://schema\.golem\.cloud/app/golem/)[^/\s]+(?P<suffix>/golem\.schema\.json\s*)$",
    )
    .unwrap()
});

/// Change only the three pin values or insert a new entry at a mapping boundary.
pub(crate) fn set_package_pin(
    source: &str,
    name: &str,
    pin: &golem_package::FilePin,
) -> anyhow::Result<String> {
    fn pairs(node: Node<'_>) -> Vec<Node<'_>> {
        let mut cursor = node.walk();
        node.named_children(&mut cursor)
            .filter(|n| matches!(n.kind(), "flow_pair" | "block_mapping_pair"))
            .collect()
    }
    let tree = parse_yaml(source)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let document = root
        .named_children(&mut cursor)
        .find(|child| child.kind() == "document")
        .ok_or_else(|| anyhow!("Missing YAML document"))?;
    let mut cursor = document.walk();
    let root = document
        .named_children(&mut cursor)
        .find_map(as_mapping)
        .ok_or_else(|| anyhow!("Missing root YAML mapping"))?;
    let find = |node, key: &str| {
        pairs(node).into_iter().find(|pair| {
            pair.child_by_field_name("key").is_some_and(|k| {
                serde_yaml::from_str::<String>(&source[k.byte_range()]).is_ok_and(|k| k == key)
            })
        })
    };
    let add = |map: Node<'_>, key: &str, value: &str| -> anyhow::Result<TextEdit> {
        let pairs = pairs(map);
        if map.kind() == "flow_mapping" {
            // Insert before the first key so trailing commas and comments stay intact.
            let (offset, suffix) = pairs
                .first()
                .map_or((map.end_byte() - 1, ""), |pair| (pair.start_byte(), ", "));
            return Ok(TextEdit::new(
                offset,
                offset,
                format!("{key}: {value}{suffix}"),
            ));
        }
        let first = pairs
            .first()
            .ok_or_else(|| anyhow!("Empty block mapping"))?;
        let offset = first.start_byte();
        let eol = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let indent = " ".repeat(first.start_position().column);
        Ok(TextEdit::new(
            offset,
            offset,
            format!("{key}: {value}{eol}{indent}"),
        ))
    };
    let edit = match find(root, "packages") {
        None => vec![add(
            root,
            "packages",
            &format!("{{{name}: {}}}", serde_json::to_string(pin)?),
        )?],
        Some(pair) => {
            let map = as_mapping(
                pair.child_by_field_name("value")
                    .ok_or_else(|| anyhow!("Missing packages map"))?,
            )
            .context("Expected an explicit YAML mapping for package pins")?;
            match find(map, name) {
                None => vec![add(map, name, &serde_json::to_string(pin)?)?],
                Some(entry) => {
                    let entry = as_mapping(
                        entry
                            .child_by_field_name("value")
                            .ok_or_else(|| anyhow!("Missing package pin"))?,
                    )
                    .context("Expected an explicit YAML mapping for package pins")?;
                    [
                        ("source", &pin.source),
                        ("version", &pin.version),
                        ("digest", &pin.digest),
                    ]
                    .into_iter()
                    .map(|(key, value)| {
                        let node = find(entry, key)
                            .and_then(|pair| pair.child_by_field_name("value"))
                            .ok_or_else(|| anyhow!("Missing pin field {key}"))?;
                        Ok(TextEdit::new(
                            node.start_byte(),
                            node.end_byte(),
                            serde_json::to_string(value)?,
                        ))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                }
            }
        }
    };
    apply_edits(source, edit)
}

pub fn split_documents(
    source: &str,
    split_root_keys: &[&str],
    split_map_keys: &[&str],
) -> anyhow::Result<Vec<String>> {
    let tree = parse_yaml(source)?;
    let root = root_mapping(&tree, source)?;
    let root_pairs = mapping_pairs(root, source)?;

    let split_root: BTreeSet<&str> = split_root_keys.iter().copied().collect();
    let split_map: BTreeSet<&str> = split_map_keys.iter().copied().collect();
    let split_all = split_root.is_empty();

    let mut docs = Vec::new();
    let mut unsplit_ranges = Vec::new();
    for pair in root_pairs {
        let key = pair.key;
        let pair_node = pair.pair_node;
        let value_node = pair.value_node;
        let should_split = split_all || split_root.contains(key.as_str());
        if !should_split {
            unsplit_ranges.push(pair_node.start_byte()..pair_node.end_byte());
            continue;
        }
        if split_map.contains(key.as_str()) {
            let header_end = line_end_at(source, pair_node.start_byte());
            let header = source[pair_node.start_byte()..header_end].to_string();
            let Some(value_node) = value_node else {
                docs.push(source[pair_node.start_byte()..pair_node.end_byte()].to_string());
                continue;
            };
            let mapping_node = as_block_mapping(value_node).unwrap_or(value_node);
            if mapping_node.kind() != "block_mapping" {
                let value: serde_yaml::Value =
                    serde_yaml::from_str(&source[value_node.byte_range()])?;
                if let Some(entries) = value.as_mapping() {
                    for (name, value) in entries {
                        docs.push(serde_yaml::to_string(&serde_yaml::Mapping::from_iter([(
                            serde_yaml::Value::String(key.clone()),
                            serde_yaml::Value::Mapping(serde_yaml::Mapping::from_iter([(
                                name.clone(),
                                value.clone(),
                            )])),
                        )]))?);
                    }
                } else {
                    docs.push(source[pair_node.start_byte()..pair_node.end_byte()].to_string());
                }
                continue;
            }
            for child in mapping_pairs(mapping_node, source)? {
                let mut doc = String::new();
                doc.push_str(&header);
                if !header.ends_with('\n') {
                    doc.push('\n');
                }
                doc.push_str(&" ".repeat(child.pair_node.start_position().column));
                doc.push_str(&source[child.pair_node.start_byte()..child.pair_node.end_byte()]);
                docs.push(doc);
            }
        } else {
            docs.push(source[pair_node.start_byte()..pair_node.end_byte()].to_string());
        }
    }

    if !unsplit_ranges.is_empty() {
        let mut combined = String::new();
        for range in unsplit_ranges {
            combined.push_str(&source[range]);
        }
        docs.push(combined);
    }

    Ok(docs)
}

pub fn add_map_entry(
    source: &str,
    path: &[&str],
    key: &str,
    value_literal: &str,
) -> anyhow::Result<String> {
    let tree = parse_yaml(source)?;
    let root = root_mapping(&tree, source)?;
    let mapping =
        find_mapping_by_path(source, root, path)?.ok_or_else(|| anyhow!("Missing map at path"))?;

    let insert_pos = mapping.end_byte();
    let indent = child_indent(source, mapping)?;
    let mut insertion = String::new();
    if !source[..insert_pos].ends_with('\n') {
        insertion.push('\n');
    }
    insertion.push_str(&" ".repeat(indent));
    insertion.push_str(key);
    insertion.push_str(": ");
    insertion.push_str(value_literal);
    insertion.push('\n');
    apply_edits(
        source,
        vec![TextEdit::new(insert_pos, insert_pos, insertion)],
    )
}

pub fn remove_map_entry(source: &str, path: &[&str], key: &str) -> anyhow::Result<String> {
    let tree = parse_yaml(source)?;
    let root = root_mapping(&tree, source)?;
    let mapping =
        find_mapping_by_path(source, root, path)?.ok_or_else(|| anyhow!("Missing map at path"))?;
    let pairs = mapping_pairs(mapping, source)?;
    let empty_after_removal = pairs.len() == 1;
    for pair in pairs {
        if pair.key == key {
            if empty_after_removal {
                return apply_edits(
                    source,
                    vec![TextEdit::new(
                        mapping.start_byte(),
                        mapping.end_byte(),
                        "{}\n",
                    )],
                );
            }
            let mut end = pair.pair_node.end_byte();
            if source[end..].starts_with('\n') {
                end += 1;
            }
            return apply_edits(
                source,
                vec![TextEdit::new(
                    line_start_at(source, pair.pair_node.start_byte()),
                    end,
                    "",
                )],
            );
        }
    }
    Err(anyhow!("Missing entry {}", key))
}

pub fn set_scalar(source: &str, path: &[&str], value_literal: &str) -> anyhow::Result<String> {
    let tree = parse_yaml(source)?;
    let root = root_mapping(&tree, source)?;
    let pair = find_pair_by_path(source, root, path)?;
    let (_, value_node) = if let Some(pair) = pair {
        pair
    } else if path.len() == 1 {
        find_pair_anywhere(source, tree.root_node(), path[0])?
            .ok_or_else(|| anyhow!("Missing entry"))?
    } else {
        return Err(anyhow!("Missing entry"));
    };
    let replacement_range = value_node.start_byte()..value_node.end_byte();
    let edits = vec![TextEdit::new(
        replacement_range.start,
        replacement_range.end,
        value_literal,
    )];
    apply_edits(source, edits)
}

pub fn update_existing_schema_references(source: &str, schema_version: &str) -> String {
    let Ok(tree) = parse_yaml(source) else {
        return source.to_string();
    };
    let Ok(root) = root_mapping(&tree, source) else {
        return source.to_string();
    };

    let header_end = root.start_byte();
    let header = &source[..header_end];
    let body = &source[header_end..];

    let mut result = String::with_capacity(source.len());
    for part in header.split_inclusive('\n') {
        let (line, line_end) = part
            .strip_suffix('\n')
            .map(|line| (line, "\n"))
            .unwrap_or((part, ""));
        let (line, carriage_return) = line
            .strip_suffix('\r')
            .map(|line| (line, "\r"))
            .unwrap_or((line, ""));

        let updated_line =
            schema_reference_replacement(line, schema_version).unwrap_or_else(|| line.to_string());

        result.push_str(&updated_line);
        result.push_str(carriage_return);
        result.push_str(line_end);
    }

    result.push_str(body);

    result
}

fn schema_reference_replacement(line: &str, schema_version: &str) -> Option<String> {
    for regex in [&*IDEA_SCHEMA_REF, &*YAML_LANGUAGE_SERVER_SCHEMA_REF] {
        if let Some(captures) = regex.captures(line) {
            return Some(format!(
                "{}{}{}",
                &captures["prefix"], schema_version, &captures["suffix"]
            ));
        }
    }

    None
}

pub fn merge_documents(base: &str, update: &str) -> anyhow::Result<String> {
    let base_tree = parse_yaml(base)?;
    let update_tree = parse_yaml(update)?;

    let base_root = root_mapping(&base_tree, base)?;
    let update_root = root_mapping(&update_tree, update)?;

    let mut edits = Vec::new();
    merge_mapping_nodes(base, base_root, update, update_root, &mut edits)?;
    let merged = apply_edits(base, edits)?;
    Ok(normalize_trailing_newlines(&merged))
}

fn normalize_trailing_newlines(source: &str) -> String {
    let trimmed = source.trim_end_matches([' ', '\t', '\r', '\n']);
    format!("{trimmed}\n")
}

fn parse_yaml(source: &str) -> anyhow::Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_yaml::LANGUAGE.into())
        .map_err(|_| anyhow!("Failed to load tree-sitter-yaml"))?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| anyhow!("Failed to parse YAML"))?;
    if tree.root_node().has_error() {
        return Err(anyhow!("Invalid YAML"));
    }
    Ok(tree)
}

fn root_mapping<'a>(tree: &'a Tree, source: &str) -> anyhow::Result<Node<'a>> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut stack = vec![root];
    let mut candidates = Vec::new();
    while let Some(node) = stack.pop() {
        if node.kind() == "block_mapping" {
            candidates.push(node);
        }
        for child in node.named_children(&mut cursor) {
            stack.push(child);
        }
    }

    let Some(first_non_ws) = tree
        .root_node()
        .utf8_text(source.as_bytes())
        .ok()
        .and_then(|text| text.find(|c: char| !c.is_whitespace()))
    else {
        return Err(anyhow!("Empty YAML"));
    };

    let mut last_non_ws = None;
    if let Ok(text) = tree.root_node().utf8_text(source.as_bytes()) {
        for (idx, ch) in text.char_indices() {
            if !ch.is_whitespace() {
                last_non_ws = Some(idx);
            }
        }
    }
    let last_non_ws = last_non_ws.unwrap_or(first_non_ws);

    for candidate in candidates.iter().rev() {
        if candidate.start_byte() <= first_non_ws && candidate.end_byte() >= last_non_ws {
            return Ok(*candidate);
        }
    }

    candidates
        .into_iter()
        .max_by_key(|node| node.end_byte().saturating_sub(node.start_byte()))
        .ok_or_else(|| anyhow!("Missing root mapping"))
}

fn find_first_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        if current.kind() == kind {
            return Some(current);
        }
        for child in current.named_children(&mut cursor) {
            stack.push(child);
        }
    }
    None
}

fn as_block_mapping<'a>(node: Node<'a>) -> Option<Node<'a>> {
    if node.kind() == "block_mapping" {
        return Some(node);
    }
    find_first_kind(node, "block_mapping")
}

struct MappingPair<'a> {
    key: String,
    pair_node: Node<'a>,
    value_node: Option<Node<'a>>,
}

fn mapping_pairs<'a>(mapping: Node<'a>, source: &str) -> anyhow::Result<Vec<MappingPair<'a>>> {
    let mut cursor = mapping.walk();
    let mut pairs = Vec::new();
    for child in mapping.named_children(&mut cursor) {
        if !matches!(child.kind(), "block_mapping_pair" | "flow_pair") {
            continue;
        }
        let key_node = child
            .child_by_field_name("key")
            .ok_or_else(|| anyhow!("Missing key in YAML pair"))?;
        let value_node = child.child_by_field_name("value");
        let key_text = source[key_node.start_byte()..key_node.end_byte()]
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        pairs.push(MappingPair {
            key: key_text,
            pair_node: child,
            value_node,
        });
    }
    Ok(pairs)
}

fn find_mapping_by_path<'a>(
    source: &str,
    mut mapping: Node<'a>,
    path: &[&str],
) -> anyhow::Result<Option<Node<'a>>> {
    for key in path {
        let mut found = None;
        for pair in mapping_pairs(mapping, source)? {
            if pair.key == *key {
                found = pair.value_node;
                break;
            }
        }
        let Some(value_node) = found else {
            return Ok(None);
        };
        let mapping_node = as_block_mapping(value_node).unwrap_or(value_node);
        if mapping_node.kind() != "block_mapping" {
            return Ok(None);
        }
        mapping = mapping_node;
    }
    Ok(Some(mapping))
}

fn find_pair_by_path<'a>(
    source: &str,
    mapping: Node<'a>,
    path: &[&str],
) -> anyhow::Result<Option<(Node<'a>, Node<'a>)>> {
    if path.is_empty() {
        return Ok(None);
    }
    let parent = if path.len() == 1 {
        Some(mapping)
    } else {
        find_mapping_by_path(source, mapping, &path[..path.len() - 1])?
    };
    let Some(parent) = parent else {
        return Ok(None);
    };
    for pair in mapping_pairs(parent, source)? {
        if pair.key == path[path.len() - 1] {
            let Some(value_node) = pair.value_node else {
                return Ok(None);
            };
            return Ok(Some((pair.pair_node, value_node)));
        }
    }
    Ok(None)
}

fn find_pair_anywhere<'a>(
    source: &str,
    root: Node<'a>,
    key: &str,
) -> anyhow::Result<Option<(Node<'a>, Node<'a>)>> {
    let mut cursor = root.walk();
    let mut stack = vec![root];
    let mut best: Option<(usize, Node<'a>, Node<'a>)> = None;
    while let Some(node) = stack.pop() {
        if node.kind() == "block_mapping_pair" {
            let key_node = node
                .child_by_field_name("key")
                .ok_or_else(|| anyhow!("Missing key in YAML pair"))?;
            let value_node = node.child_by_field_name("value");
            let key_text = source[key_node.start_byte()..key_node.end_byte()]
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if key_text == key {
                let mut depth = 0usize;
                let mut current = node;
                while let Some(parent) = current.parent() {
                    if parent.kind() == "block_mapping_pair" {
                        depth += 1;
                    }
                    current = parent;
                }
                if let Some(value_node) = value_node {
                    match best {
                        Some((best_depth, _, _)) if best_depth <= depth => {}
                        _ => best = Some((depth, node, value_node)),
                    }
                }
            }
        }
        for child in node.named_children(&mut cursor) {
            stack.push(child);
        }
    }
    Ok(best.map(|(_, pair, value)| (pair, value)))
}

fn child_indent(source: &str, mapping: Node<'_>) -> anyhow::Result<usize> {
    let mut cursor = mapping.walk();
    for child in mapping.named_children(&mut cursor) {
        if child.kind() == "block_mapping_pair" {
            let line_start = line_start_at(source, child.start_byte());
            return Ok(child.start_byte() - line_start);
        }
    }
    let line_start = line_start_at(source, mapping.start_byte());
    Ok(mapping.start_byte() - line_start + 2)
}

fn line_start_at(source: &str, pos: usize) -> usize {
    source[..pos].rfind('\n').map(|idx| idx + 1).unwrap_or(0)
}

fn line_end_at(source: &str, pos: usize) -> usize {
    source[pos..]
        .find('\n')
        .map(|idx| pos + idx + 1)
        .unwrap_or_else(|| source.len())
}

fn merge_mapping_nodes(
    base_source: &str,
    base_mapping: Node<'_>,
    update_source: &str,
    update_mapping: Node<'_>,
    edits: &mut Vec<TextEdit>,
) -> anyhow::Result<()> {
    let base_pairs = mapping_pairs(base_mapping, base_source)?;
    let update_pairs = mapping_pairs(update_mapping, update_source)?;
    let mut base_index = std::collections::HashMap::new();
    let mut missing_insertions = Vec::<String>::new();
    for (idx, pair) in base_pairs.iter().enumerate() {
        base_index.insert(pair.key.clone(), (idx, pair.pair_node, pair.value_node));
    }

    for update_pair in update_pairs {
        if let Some((_, base_pair, base_value)) = base_index.get(&update_pair.key) {
            match (base_value, update_pair.value_node) {
                (Some(base_value), Some(update_value)) => {
                    merge_value_nodes(
                        base_source,
                        *base_value,
                        update_source,
                        update_value,
                        edits,
                    )?;
                }
                (None, Some(update_value)) => {
                    let pair_indent = value_indent(base_source, base_pair.start_byte());
                    let base_pair_text =
                        base_source[base_pair.start_byte()..base_pair.end_byte()].trim_end();
                    let mut insertion = String::new();
                    insertion.push_str(base_pair_text);
                    insertion.push('\n');
                    insertion.push_str(&reindent_block(
                        update_source,
                        update_value.start_byte(),
                        update_value.end_byte(),
                        pair_indent + 2,
                    ));
                    insertion.push('\n');
                    edits.push(TextEdit::new(
                        base_pair.start_byte(),
                        base_pair.end_byte(),
                        insertion,
                    ));
                }
                _ => {}
            }
            continue;
        }

        if base_mapping.kind() == "flow_mapping" {
            let value = update_pair.value_node.context("Missing YAML value")?;
            let value: serde_yaml::Value = serde_yaml::from_str(&reindent_block(
                update_source,
                value.start_byte(),
                value.end_byte(),
                0,
            ))?;
            missing_insertions.push(format!(
                "{}: {}",
                serde_json::to_string(&update_pair.key)?,
                serde_json::to_string(&value)?
            ));
            continue;
        }
        let mut insertion = reindent_block(
            update_source,
            update_pair.pair_node.start_byte(),
            update_pair.pair_node.end_byte(),
            mapping_child_indent(base_source, base_mapping)?,
        );
        if !insertion.ends_with('\n') {
            insertion.push('\n');
        }
        missing_insertions.push(insertion);
    }

    if !missing_insertions.is_empty() {
        if base_mapping.kind() == "flow_mapping" {
            let suffix = if base_pairs.is_empty() { "" } else { ", " };
            edits.push(TextEdit::new(
                base_mapping.start_byte() + 1,
                base_mapping.start_byte() + 1,
                format!("{}{suffix}", missing_insertions.join(", ")),
            ));
            return Ok(());
        }
        let insert_pos = if let Some(pair) = base_pairs.last() {
            pair.pair_node.end_byte()
        } else {
            base_mapping.end_byte()
        };
        let prefix = if base_source[..insert_pos].ends_with('\n') {
            ""
        } else {
            "\n"
        };

        edits.push(TextEdit::new(
            insert_pos,
            insert_pos,
            format!("{prefix}{}", missing_insertions.concat()),
        ));
    }

    Ok(())
}

fn as_mapping(node: Node<'_>) -> Option<Node<'_>> {
    if matches!(node.kind(), "block_mapping" | "flow_mapping") {
        return Some(node);
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| matches!(child.kind(), "block_mapping" | "flow_mapping"))
}

fn merge_value_nodes(
    base_source: &str,
    base_value: Node<'_>,
    update_source: &str,
    update_value: Node<'_>,
    edits: &mut Vec<TextEdit>,
) -> anyhow::Result<()> {
    if let (Some(base_map), Some(update_map)) = (as_mapping(base_value), as_mapping(update_value)) {
        return merge_mapping_nodes(base_source, base_map, update_source, update_map, edits);
    }
    if let (Some(base_seq), Some(update_seq)) = (
        as_block_sequence(base_value),
        as_block_sequence(update_value),
    ) {
        return merge_sequence_nodes(base_source, base_seq, update_source, update_seq, edits);
    }

    let replacement = if base_value
        .parent()
        .is_some_and(|parent| parent.kind() == "flow_pair")
    {
        let value: serde_yaml::Value = serde_yaml::from_str(&reindent_block(
            update_source,
            update_value.start_byte(),
            update_value.end_byte(),
            0,
        ))?;
        serde_json::to_string(&value)?
    } else {
        update_source[update_value.start_byte()..update_value.end_byte()]
            .trim()
            .to_string()
    };
    edits.push(TextEdit::new(
        base_value.start_byte(),
        base_value.end_byte(),
        replacement,
    ));
    Ok(())
}

fn merge_sequence_nodes(
    base_source: &str,
    base_seq: Node<'_>,
    update_source: &str,
    update_seq: Node<'_>,
    edits: &mut Vec<TextEdit>,
) -> anyhow::Result<()> {
    let base_items = sequence_items(base_seq);
    let update_items = sequence_items(update_seq);
    let mut existing = std::collections::HashSet::new();
    for item in &base_items {
        let text = normalize_block_text(base_source, item.start_byte(), item.end_byte());
        existing.insert(text);
    }

    let indent = sequence_item_indent(base_source, base_seq)?;
    let insert_pos = if let Some(last) = base_items.last() {
        last.end_byte()
    } else {
        base_seq.end_byte()
    };

    let mut inserts = String::new();
    for item in update_items {
        let text = normalize_block_text(update_source, item.start_byte(), item.end_byte());
        if existing.contains(&text) {
            continue;
        }
        existing.insert(text);
        let reindented = reindent_block(update_source, item.start_byte(), item.end_byte(), indent);
        inserts.push('\n');
        inserts.push_str(&reindented);
    }

    if !inserts.is_empty() {
        edits.push(TextEdit::new(insert_pos, insert_pos, inserts));
    }
    Ok(())
}

fn sequence_items(sequence: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = sequence.walk();
    sequence
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "block_sequence_item")
        .collect()
}

fn as_block_sequence<'a>(node: Node<'a>) -> Option<Node<'a>> {
    if node.kind() == "block_sequence" {
        return Some(node);
    }
    find_first_kind(node, "block_sequence")
}

fn mapping_child_indent(source: &str, mapping: Node<'_>) -> anyhow::Result<usize> {
    let mut cursor = mapping.walk();
    for child in mapping.named_children(&mut cursor) {
        if child.kind() == "block_mapping_pair" {
            return Ok(value_indent(source, child.start_byte()));
        }
    }
    let line_start = line_start_at(source, mapping.start_byte());
    Ok(mapping.start_byte() - line_start + 2)
}

fn sequence_item_indent(source: &str, sequence: Node<'_>) -> anyhow::Result<usize> {
    let items = sequence_items(sequence);
    if let Some(item) = items.first() {
        return Ok(value_indent(source, item.start_byte()));
    }
    let line_start = line_start_at(source, sequence.start_byte());
    Ok(sequence.start_byte() - line_start + 2)
}

fn value_indent(source: &str, pos: usize) -> usize {
    pos - line_start_at(source, pos)
}

fn reindent_block(source: &str, start: usize, end: usize, new_indent: usize) -> String {
    let text = &source[start..end];
    let old_indent = line_indent_at(source, start);
    let new_indent_str = " ".repeat(new_indent);
    let mut out = String::new();
    for (idx, line) in text.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.starts_with(&old_indent) {
            out.push_str(&new_indent_str);
            out.push_str(&line[old_indent.len()..]);
        } else if old_indent.trim().is_empty() {
            let leading = line.chars().take_while(|ch| *ch == ' ').count();
            let trimmed = &line[leading..];
            out.push_str(&new_indent_str);
            out.push_str(&" ".repeat(leading));
            out.push_str(trimmed);
        } else {
            out.push_str(&new_indent_str);
            out.push_str(line);
        }
    }
    out
}

fn normalize_block_text(source: &str, start: usize, end: usize) -> String {
    let text = &source[start..end];
    let lines: Vec<&str> = text.lines().collect();
    let min_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|l| {
            if l.len() >= min_indent {
                l[min_indent..].trim_end()
            } else {
                l.trim()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn line_indent_at(source: &str, pos: usize) -> String {
    let line_start = line_start_at(source, pos);
    source[line_start..pos]
        .chars()
        .take_while(|ch| *ch == ' ')
        .collect()
}

#[cfg(test)]
mod package_pin_tests {
    use super::set_package_pin;
    use golem_package::FilePin;
    use test_r::test;

    #[test]
    fn updates_block_and_flow_pins_without_touching_comments_or_line_endings() {
        let pin = FilePin {
            source: "new.tar".into(),
            version: "2.0.0".into(),
            digest: "sha256:new".into(),
        };
        for original in [
            "# Package pins\r\npackages:\r\n  sample:\r\n    source: old.tar # source\r\n    version: 1.0.0 # version\r\n    digest: sha256:old # digest\r\n",
            "packages: {sample: {source: old.tar, # source\n  version: 1.0.0, digest: sha256:old}} # pins\n",
        ] {
            let expected = original
                .replace("old.tar", "\"new.tar\"")
                .replace("1.0.0", "\"2.0.0\"")
                .replace("sha256:old", "\"sha256:new\"");
            assert_eq!(set_package_pin(original, "sample", &pin).unwrap(), expected);
        }
    }
}

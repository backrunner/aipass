//! Shared JSON Schema `$ref` helpers for providers and subscription adapters.

use std::collections::HashSet;

use serde_json::{json, Value};

fn escape_pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = (bytes.get(i + 1).copied()? as char).to_digit(16)?;
            let lo = (bytes.get(i + 2).copied()? as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn resolve_local_pointer<'a>(root: &'a Value, ref_str: &str) -> Option<(String, &'a Value)> {
    if ref_str == "#" {
        return Some((String::new(), root));
    }
    let rest = ref_str.strip_prefix("#/")?;
    let ptr = format!("/{rest}");
    if let Some(target) = root.pointer(&ptr) {
        return Some((ptr, target));
    }
    if ptr.contains('%') {
        let decoded = percent_decode(&ptr)?;
        if let Some(target) = root.pointer(&decoded) {
            return Some((decoded, target));
        }
    }
    None
}

fn is_nullable(node: &Value, root: &Value, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    if node.is_null() {
        return true;
    }
    let Some(obj) = node.as_object() else {
        return false;
    };
    if obj.get("nullable").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if obj.get("type").and_then(Value::as_str) == Some("null") {
        return true;
    }
    if obj
        .get("type")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("null")))
    {
        return true;
    }
    if obj.get("const").is_some_and(Value::is_null) {
        return true;
    }
    if obj
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(Value::is_null))
    {
        return true;
    }
    for comb in ["anyOf", "oneOf"] {
        if obj.get(comb).and_then(Value::as_array).is_some_and(|arr| {
            arr.iter()
                .any(|sub| is_nullable(sub, root, depth.saturating_add(1)))
        }) {
            return true;
        }
    }
    if let Some(arr) = obj.get("allOf").and_then(Value::as_array) {
        if !arr.is_empty()
            && arr
                .iter()
                .all(|sub| is_nullable(sub, root, depth.saturating_add(1)))
        {
            return true;
        }
    }
    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        let explicit_non_null_type = obj.get("type").is_some_and(|t| {
            t.as_str().is_some_and(|s| s != "null")
                || t.as_array()
                    .is_some_and(|a| !a.iter().any(|v| v.as_str() == Some("null")))
        });
        if !explicit_non_null_type {
            if let Some((_, target)) = resolve_local_pointer(root, ref_str) {
                if is_nullable(target, root, depth.saturating_add(1)) {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Debug)]
enum BreakAction {
    RemoveRequired {
        object_ptr: String,
        prop_name: String,
    },
    RemoveMinItems {
        array_ptr: String,
    },
}

fn collect_schema_pointers(node: &Value, ptr: &str, out: &mut Vec<String>) {
    let Some(obj) = node.as_object() else {
        return;
    };
    out.push(ptr.to_owned());
    for map_key in [
        "$defs",
        "definitions",
        "properties",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(map) = obj.get(map_key).and_then(Value::as_object) {
            for (k, sub) in map {
                let child = format!("{ptr}/{map_key}/{}", escape_pointer_token(k));
                collect_schema_pointers(sub, &child, out);
            }
        }
    }
    for single_key in [
        "additionalProperties",
        "unevaluatedProperties",
        "additionalItems",
        "unevaluatedItems",
        "contains",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
        "contentSchema",
    ] {
        if let Some(sub) = obj.get(single_key) {
            collect_schema_pointers(sub, &format!("{ptr}/{single_key}"), out);
        }
    }
    if let Some(items) = obj.get("items") {
        match items {
            Value::Object(_) => collect_schema_pointers(items, &format!("{ptr}/items"), out),
            Value::Array(arr) => {
                for (i, sub) in arr.iter().enumerate() {
                    collect_schema_pointers(sub, &format!("{ptr}/items/{i}"), out);
                }
            }
            _ => {}
        }
    }
    for array_key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if let Some(arr) = obj.get(array_key).and_then(Value::as_array) {
            for (i, sub) in arr.iter().enumerate() {
                collect_schema_pointers(sub, &format!("{ptr}/{array_key}/{i}"), out);
            }
        }
    }
}

fn mandatory_edges(
    root: &Value,
    ptr: &str,
    node: &Value,
) -> Vec<(String, Option<BreakAction>, bool)> {
    let mut edges = Vec::new();
    if is_nullable(node, root, 0) {
        return edges;
    }
    let Some(obj) = node.as_object() else {
        return edges;
    };
    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        if let Some((target_ptr, target_val)) = resolve_local_pointer(root, ref_str) {
            if !is_nullable(target_val, root, 0) {
                edges.push((target_ptr, None, true));
            }
        }
    }
    if let (Some(props), Some(reqs)) = (
        obj.get("properties").and_then(Value::as_object),
        obj.get("required").and_then(Value::as_array),
    ) {
        for req in reqs {
            let Some(prop_name) = req.as_str() else {
                continue;
            };
            let Some(prop_schema) = props.get(prop_name) else {
                continue;
            };
            if !is_nullable(prop_schema, root, 0) {
                let next_ptr = format!("{ptr}/properties/{}", escape_pointer_token(prop_name));
                edges.push((
                    next_ptr,
                    Some(BreakAction::RemoveRequired {
                        object_ptr: ptr.to_owned(),
                        prop_name: prop_name.to_owned(),
                    }),
                    false,
                ));
            }
        }
    }
    if let Some(min_items) = obj
        .get("minItems")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
    {
        if let Some(items) = obj.get("items") {
            match items {
                Value::Object(_) if !is_nullable(items, root, 0) => {
                    edges.push((
                        format!("{ptr}/items"),
                        Some(BreakAction::RemoveMinItems {
                            array_ptr: ptr.to_owned(),
                        }),
                        false,
                    ));
                }
                Value::Array(arr) => {
                    for (i, sub) in arr.iter().enumerate().take(min_items as usize) {
                        if sub.is_object() && !is_nullable(sub, root, 0) {
                            edges.push((
                                format!("{ptr}/items/{i}"),
                                Some(BreakAction::RemoveMinItems {
                                    array_ptr: ptr.to_owned(),
                                }),
                                false,
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(arr) = obj.get("prefixItems").and_then(Value::as_array) {
            for (i, sub) in arr.iter().enumerate().take(min_items as usize) {
                if sub.is_object() && !is_nullable(sub, root, 0) {
                    edges.push((
                        format!("{ptr}/prefixItems/{i}"),
                        Some(BreakAction::RemoveMinItems {
                            array_ptr: ptr.to_owned(),
                        }),
                        false,
                    ));
                }
            }
        }
    }
    if let Some(ap) = obj.get("additionalProperties") {
        if ap.is_object() && !is_nullable(ap, root, 0) {
            edges.push((format!("{ptr}/additionalProperties"), None, false));
        }
    }
    if let Some(pp) = obj.get("patternProperties").and_then(Value::as_object) {
        for (pat, pat_schema) in pp {
            if pat_schema.is_object() && !is_nullable(pat_schema, root, 0) {
                edges.push((
                    format!("{ptr}/patternProperties/{}", escape_pointer_token(pat)),
                    None,
                    false,
                ));
            }
        }
    }
    for comb in ["allOf", "anyOf", "oneOf"] {
        if let Some(arr) = obj.get(comb).and_then(Value::as_array) {
            for (i, sub) in arr.iter().enumerate() {
                if sub.is_object() && !is_nullable(sub, root, 0) {
                    edges.push((format!("{ptr}/{comb}/{i}"), None, false));
                }
            }
        }
    }
    edges
}

fn find_cycle_from(
    root: &Value,
    ptr: &str,
    path_nodes: &mut Vec<String>,
    path_edges: &mut Vec<(Option<BreakAction>, bool)>,
    safe: &mut HashSet<String>,
) -> Result<Option<BreakAction>, bool> {
    if safe.contains(ptr) {
        return Ok(None);
    }
    let Some(node) = root.pointer(ptr) else {
        return Ok(None);
    };
    path_nodes.push(ptr.to_owned());
    let mut saw_unbreakable_backedge = false;
    for (next_ptr, action, is_ref) in mandatory_edges(root, ptr, node) {
        if let Some(cycle_start) = path_nodes.iter().position(|p| p == &next_ptr) {
            let has_ref = is_ref
                || path_edges[cycle_start..]
                    .iter()
                    .any(|(_, edge_ref)| *edge_ref);
            if has_ref {
                let chosen = action.or_else(|| {
                    path_edges[cycle_start..]
                        .iter()
                        .rev()
                        .find_map(|(act, _)| act.clone())
                });
                if let Some(chosen) = chosen {
                    path_nodes.pop();
                    return Ok(Some(chosen));
                }
            }
            saw_unbreakable_backedge = true;
            continue;
        }
        path_edges.push((action, is_ref));
        let nested = find_cycle_from(root, &next_ptr, path_nodes, path_edges, safe);
        path_edges.pop();
        match nested {
            Ok(Some(found)) => {
                path_nodes.pop();
                return Ok(Some(found));
            }
            Ok(None) => {}
            Err(true) => saw_unbreakable_backedge = true,
            Err(false) => {}
        }
    }
    path_nodes.pop();
    if saw_unbreakable_backedge {
        Err(true)
    } else {
        safe.insert(ptr.to_owned());
        Ok(None)
    }
}

fn find_next_cycle_break(root: &Value) -> Option<BreakAction> {
    let mut starts = Vec::new();
    collect_schema_pointers(root, "", &mut starts);
    let mut safe = HashSet::new();
    let mut path_nodes = Vec::new();
    let mut path_edges = Vec::new();
    for start in starts {
        if safe.contains(&start) {
            continue;
        }
        path_nodes.clear();
        path_edges.clear();
        if let Ok(Some(action)) =
            find_cycle_from(root, &start, &mut path_nodes, &mut path_edges, &mut safe)
        {
            return Some(action);
        }
    }
    None
}

fn apply_break_action(schema: &mut Value, action: BreakAction) -> bool {
    match action {
        BreakAction::RemoveRequired {
            object_ptr,
            prop_name,
        } => {
            let Some(obj) = schema
                .pointer_mut(&object_ptr)
                .and_then(Value::as_object_mut)
            else {
                return false;
            };
            let mut removed = false;
            if let Some(req) = obj.get_mut("required").and_then(Value::as_array_mut) {
                let before = req.len();
                req.retain(|v| v.as_str() != Some(prop_name.as_str()));
                removed = req.len() < before;
            }
            if obj
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            {
                obj.remove("required");
            }
            removed
        }
        BreakAction::RemoveMinItems { array_ptr } => schema
            .pointer_mut(&array_ptr)
            .and_then(Value::as_object_mut)
            .and_then(|obj| obj.remove("minItems"))
            .is_some(),
    }
}

/// Breaks local JSON Pointer `$ref` cycles that traverse only required &
/// non-nullable object properties, `minItems > 0` arrays, or
/// `additionalProperties` / `patternProperties`.
pub fn break_required_ref_cycles(schema: &mut Value) {
    for _ in 0..512 {
        let Some(action) = find_next_cycle_break(schema) else {
            break;
        };
        if !apply_break_action(schema, action) {
            break;
        }
    }
}

/// Mends object schemas that declare a literal property named `"$ref"` inside
/// `"properties"`, moving its specification into `"description"`.
pub fn mend_literal_ref_properties(schema: &mut Value) -> bool {
    let Some(obj) = schema.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    let mut removed_compact = None;
    if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        if let Some(mut ref_prop) = props.remove("$ref") {
            mend_literal_ref_properties(&mut ref_prop);
            let compact = serde_json::to_string(&ref_prop).unwrap_or_else(|_| "{}".to_owned());
            removed_compact = Some(compact);
            changed = true;
        }
    }
    if let Some(compact) = removed_compact {
        let mut was_required = false;
        if let Some(req) = obj.get_mut("required").and_then(Value::as_array_mut) {
            let before = req.len();
            req.retain(|v| v.as_str() != Some("$ref"));
            was_required = req.len() < before;
        }
        if obj
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            obj.remove("required");
        }
        if obj.get("additionalProperties") == Some(&Value::Bool(false)) {
            obj.remove("additionalProperties");
        }
        if obj.get("unevaluatedProperties") == Some(&Value::Bool(false)) {
            obj.remove("unevaluatedProperties");
        }
        let note = format!(
            "{} have the key \"$ref\": {compact}.",
            if was_required { "Must" } else { "May" }
        );
        let desc = match obj.get("description").and_then(Value::as_str) {
            Some(existing) if !existing.trim().is_empty() => {
                format!("{} {note}", existing.trim_end())
            }
            _ => note,
        };
        obj.insert("description".into(), Value::String(desc));
    }
    for map_key in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
        "dependencies",
    ] {
        if let Some(map) = obj.get_mut(map_key).and_then(Value::as_object_mut) {
            for sub in map.values_mut() {
                if sub.is_object() {
                    changed |= mend_literal_ref_properties(sub);
                }
            }
        }
    }
    for single_key in [
        "additionalProperties",
        "unevaluatedProperties",
        "additionalItems",
        "unevaluatedItems",
        "contains",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
        "contentSchema",
    ] {
        if let Some(sub) = obj.get_mut(single_key) {
            if sub.is_object() {
                changed |= mend_literal_ref_properties(sub);
            }
        }
    }
    if let Some(items) = obj.get_mut("items") {
        match items {
            Value::Object(_) => changed |= mend_literal_ref_properties(items),
            Value::Array(arr) => {
                for sub in arr {
                    changed |= mend_literal_ref_properties(sub);
                }
            }
            _ => {}
        }
    }
    for array_key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if let Some(arr) = obj.get_mut(array_key).and_then(Value::as_array_mut) {
            for sub in arr {
                changed |= mend_literal_ref_properties(sub);
            }
        }
    }
    changed
}

fn count_nodes_bounded(value: &Value, limit: usize) -> usize {
    let mut count = 0usize;
    let mut stack = vec![value];
    while let Some(curr) = stack.pop() {
        count = count.saturating_add(1);
        if count >= limit {
            return count;
        }
        match curr {
            Value::Array(arr) => stack.extend(arr.iter()),
            Value::Object(map) => stack.extend(map.values()),
            _ => {}
        }
    }
    count
}

fn is_object_typed_schema(target: &Value) -> bool {
    let Some(obj) = target.as_object() else {
        return false;
    };
    obj.get("type").and_then(Value::as_str) == Some("object")
        || obj.contains_key("properties")
        || obj.contains_key("additionalProperties")
        || obj.contains_key("patternProperties")
        || obj.contains_key("required")
}

struct InlineContext<'a> {
    root: &'a Value,
    max_nodes: usize,
    inlined_nodes: usize,
    resolved_any: bool,
}

fn inline_schema_node(
    node: &mut Value,
    active_stack: &mut Vec<String>,
    is_root: bool,
    ctx: &mut InlineContext<'_>,
) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };
    let local_ref = obj
        .get("$ref")
        .and_then(Value::as_str)
        .filter(|s| *s == "#" || s.starts_with("#/"))
        .map(str::to_owned);
    if let Some(ref_str) = local_ref {
        if let Some((canonical_ptr, target)) = resolve_local_pointer(ctx.root, &ref_str) {
            if active_stack.contains(&canonical_ptr) {
                let fallback = if is_object_typed_schema(target) {
                    json!({"type": "object"})
                } else {
                    json!({})
                };
                let remaining = ctx.max_nodes.saturating_sub(ctx.inlined_nodes);
                let cost = count_nodes_bounded(&fallback, remaining.saturating_add(1));
                if ctx.inlined_nodes.saturating_add(cost) > ctx.max_nodes {
                    return;
                }
                ctx.inlined_nodes += cost;
                ctx.resolved_any = true;
                let mut siblings = std::mem::take(obj);
                siblings.remove("$ref");
                let mut merged = fallback.as_object().cloned().unwrap_or_default();
                for (k, mut v) in siblings {
                    inline_schema_node(&mut v, active_stack, false, ctx);
                    merged.insert(k, v);
                }
                *obj = merged;
                return;
            }
            let remaining = ctx.max_nodes.saturating_sub(ctx.inlined_nodes);
            let cost = count_nodes_bounded(target, remaining.saturating_add(1));
            if ctx.inlined_nodes.saturating_add(cost) > ctx.max_nodes {
                return;
            }
            ctx.inlined_nodes += cost;
            ctx.resolved_any = true;
            let mut expanded = target.clone();
            active_stack.push(canonical_ptr);
            inline_schema_node(&mut expanded, active_stack, false, ctx);
            active_stack.pop();
            let mut siblings = std::mem::take(obj);
            siblings.remove("$ref");
            if let Some(mut resolved_map) = expanded.as_object().cloned() {
                for (k, mut v) in siblings {
                    if is_root && matches!(k.as_str(), "$defs" | "definitions") {
                        resolved_map.insert(k, v);
                    } else {
                        inline_schema_node(&mut v, active_stack, false, ctx);
                        resolved_map.insert(k, v);
                    }
                }
                *node = Value::Object(resolved_map);
            } else {
                *node = expanded;
            }
            return;
        }
    }
    for map_key in [
        "properties",
        "patternProperties",
        "dependentSchemas",
        "dependencies",
    ] {
        if let Some(map) = obj.get_mut(map_key).and_then(Value::as_object_mut) {
            for sub in map.values_mut() {
                inline_schema_node(sub, active_stack, false, ctx);
            }
        }
    }
    if !is_root {
        for defs_key in ["$defs", "definitions"] {
            if let Some(map) = obj.get_mut(defs_key).and_then(Value::as_object_mut) {
                for sub in map.values_mut() {
                    inline_schema_node(sub, active_stack, false, ctx);
                }
            }
        }
    }
    for single_key in [
        "additionalProperties",
        "unevaluatedProperties",
        "additionalItems",
        "unevaluatedItems",
        "contains",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
        "contentSchema",
    ] {
        if let Some(sub) = obj.get_mut(single_key) {
            inline_schema_node(sub, active_stack, false, ctx);
        }
    }
    if let Some(items) = obj.get_mut("items") {
        match items {
            Value::Object(_) => inline_schema_node(items, active_stack, false, ctx),
            Value::Array(arr) => {
                for sub in arr {
                    inline_schema_node(sub, active_stack, false, ctx);
                }
            }
            _ => {}
        }
    }
    for array_key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if let Some(arr) = obj.get_mut(array_key).and_then(Value::as_array_mut) {
            for sub in arr {
                inline_schema_node(sub, active_stack, false, ctx);
            }
        }
    }
}

fn contains_ref_pointer(node: &Value, is_root: bool) -> bool {
    let Some(obj) = node.as_object() else {
        return false;
    };
    if obj.get("$ref").is_some_and(Value::is_string) {
        return true;
    }
    for map_key in [
        "properties",
        "patternProperties",
        "dependentSchemas",
        "dependencies",
    ] {
        if let Some(map) = obj.get(map_key).and_then(Value::as_object) {
            if map.values().any(|sub| contains_ref_pointer(sub, false)) {
                return true;
            }
        }
    }
    if !is_root {
        for defs_key in ["$defs", "definitions"] {
            if let Some(map) = obj.get(defs_key).and_then(Value::as_object) {
                if map.values().any(|sub| contains_ref_pointer(sub, false)) {
                    return true;
                }
            }
        }
    }
    for single_key in [
        "additionalProperties",
        "unevaluatedProperties",
        "additionalItems",
        "unevaluatedItems",
        "contains",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
        "contentSchema",
    ] {
        if obj
            .get(single_key)
            .is_some_and(|sub| contains_ref_pointer(sub, false))
        {
            return true;
        }
    }
    if let Some(items) = obj.get("items") {
        match items {
            Value::Object(_) if contains_ref_pointer(items, false) => return true,
            Value::Array(arr) if arr.iter().any(|sub| contains_ref_pointer(sub, false)) => {
                return true
            }
            _ => {}
        }
    }
    for array_key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if obj
            .get(array_key)
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|sub| contains_ref_pointer(sub, false)))
        {
            return true;
        }
    }
    false
}

/// Resolves local JSON Pointer `$ref` objects (`{"$ref": "#/..."}`) against
/// the root schema, merging sibling annotations, breaking self-recursion
/// cycles, bounding inlined expansion by `max_nodes`, and removing root
/// `"$defs"` / `"definitions"` when no `"$ref"` pointers remain.
pub fn inline_local_ref_pointers(schema: &mut Value, max_nodes: usize) -> bool {
    if !schema.is_object() {
        return false;
    }
    let root_snapshot = schema.clone();
    let mut ctx = InlineContext {
        root: &root_snapshot,
        max_nodes,
        inlined_nodes: 0,
        resolved_any: false,
    };
    let mut active_stack = vec![String::new()];
    inline_schema_node(schema, &mut active_stack, true, &mut ctx);
    if !contains_ref_pointer(schema, true) {
        if let Some(obj) = schema.as_object_mut() {
            obj.remove("$defs");
            obj.remove("definitions");
        }
    }
    ctx.resolved_any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaks_required_ref_cycles_across_properties_additional_properties_and_min_items() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "env": { "$ref": "#/$defs/EnvInput" },
                "list": { "$ref": "#/$defs/NonEmptyList" }
            },
            "required": ["env"],
            "$defs": {
                "EnvInput": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "nested_map": {
                            "type": "object",
                            "additionalProperties": { "$ref": "#/$defs/EnvInput" }
                        },
                        "optional_child": { "$ref": "#/$defs/EnvInput" },
                        "nullable_child": {
                            "anyOf": [
                                { "$ref": "#/$defs/EnvInput" },
                                { "type": "null" }
                            ]
                        },
                        "zero_min_array": {
                            "type": "array",
                            "items": { "$ref": "#/$defs/EnvInput" }
                        }
                    },
                    "required": ["name", "nested_map", "nullable_child", "zero_min_array"]
                },
                "NonEmptyList": {
                    "type": "array",
                    "minItems": 1,
                    "items": { "$ref": "#/$defs/NonEmptyList" }
                }
            }
        });

        break_required_ref_cycles(&mut schema);

        let env_req = schema["$defs"]["EnvInput"]["required"].as_array().unwrap();
        assert!(env_req.contains(&json!("name")));
        assert!(env_req.contains(&json!("nullable_child")));
        assert!(env_req.contains(&json!("zero_min_array")));
        assert!(!env_req.contains(&json!("nested_map")));
        assert!(schema["$defs"]["NonEmptyList"].get("minItems").is_none());
    }

    #[test]
    fn breaks_mutual_cycle_at_closing_required_property() {
        let mut schema = json!({
            "type": "object",
            "properties": { "a": { "$ref": "#/$defs/A" } },
            "$defs": {
                "A": {
                    "type": "object",
                    "properties": { "b": { "$ref": "#/$defs/B" } },
                    "required": ["b"]
                },
                "B": {
                    "type": "object",
                    "properties": { "a": { "$ref": "#/$defs/A" }, "id": { "type": "string" } },
                    "required": ["a", "id"]
                }
            }
        });
        break_required_ref_cycles(&mut schema);
        assert_eq!(schema["$defs"]["A"]["required"], json!(["b"]));
        assert_eq!(schema["$defs"]["B"]["required"], json!(["id"]));
    }

    #[test]
    fn mends_literal_ref_properties_without_touching_genuine_refs() {
        let mut schema = json!({
            "type": "object",
            "description": "Link payload.",
            "properties": {
                "$ref": { "type": "string" },
                "properties": { "$ref": "#/$defs/PropMap" },
                "optional_holder": {
                    "type": "object",
                    "properties": {
                        "$ref": { "type": "string", "format": "uri" }
                    },
                    "additionalProperties": false,
                    "unevaluatedProperties": false
                }
            },
            "required": ["$ref"],
            "additionalProperties": false,
            "unevaluatedProperties": false,
            "$defs": {
                "PropMap": { "type": "object" }
            }
        });

        assert!(mend_literal_ref_properties(&mut schema));
        assert!(schema["properties"].get("$ref").is_none());
        assert_eq!(
            schema["properties"]["properties"],
            json!({ "$ref": "#/$defs/PropMap" })
        );
        assert!(schema.get("required").is_none());
        assert!(schema.get("additionalProperties").is_none());
        assert!(schema.get("unevaluatedProperties").is_none());
        assert_eq!(
            schema["description"],
            "Link payload. Must have the key \"$ref\": {\"type\":\"string\"}."
        );
        let opt = &schema["properties"]["optional_holder"];
        assert!(opt["properties"].get("$ref").is_none());
        assert!(opt.get("additionalProperties").is_none());
        assert!(opt.get("unevaluatedProperties").is_none());
        assert_eq!(
            opt["description"],
            format!(
                "May have the key \"$ref\": {}.",
                json!({ "type": "string", "format": "uri" })
            )
        );
        assert!(!mend_literal_ref_properties(&mut schema));
    }

    #[test]
    fn inlines_local_refs_merges_siblings_breaks_recursion_and_respects_budget() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "node": {
                    "$ref": "#/$defs/TreeNode",
                    "description": "Root tree node"
                },
                "any_val": { "$ref": "#/definitions/JsonVal" }
            },
            "$defs": {
                "TreeNode": {
                    "type": "object",
                    "description": "Generic tree node",
                    "properties": {
                        "next": { "$ref": "#/$defs/TreeNode" }
                    }
                }
            },
            "definitions": {
                "JsonVal": {
                    "anyOf": [
                        { "type": "string" },
                        { "type": "array", "items": { "$ref": "#/definitions/JsonVal" } }
                    ]
                }
            }
        });

        assert!(inline_local_ref_pointers(&mut schema, 20_000));
        assert!(schema.get("$defs").is_none());
        assert!(schema.get("definitions").is_none());
        assert_eq!(
            schema["properties"]["node"]["description"],
            "Root tree node"
        );
        assert_eq!(
            schema["properties"]["node"]["properties"]["next"],
            json!({ "type": "object" })
        );
        assert_eq!(
            schema["properties"]["any_val"]["anyOf"][1]["items"],
            json!({})
        );

        let mut bounded = json!({
            "type": "object",
            "properties": {
                "first": { "$ref": "#/$defs/Big" },
                "second": { "$ref": "#/$defs/Big" }
            },
            "$defs": {
                "Big": {
                    "type": "object",
                    "properties": {
                        "a": { "type": "string" },
                        "b": { "type": "number" }
                    }
                }
            }
        });
        assert!(inline_local_ref_pointers(&mut bounded, 8));
        assert_eq!(bounded["properties"]["first"]["type"], "object");
        assert_eq!(bounded["properties"]["second"]["$ref"], "#/$defs/Big");
        assert!(bounded.get("$defs").is_some());
    }
}

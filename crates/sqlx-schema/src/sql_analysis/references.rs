//! Every name a statement mentions, found by walking its whole parse tree.
//!
//! The tree is walked through its serde serialization rather than node by
//! node, so no kind of node can be overlooked: relation references
//! (`RangeVar`), type names, function calls, operators, operator classes and
//! column references are recognised wherever they occur, however deeply
//! nested. Names hidden in string literals are recognised where PostgreSQL
//! resolves them: `nextval('s')` and friends, `'t'::regclass`.

use std::collections::BTreeSet;

use pg_query::NodeEnum;
use serde_json::{Map, Value};

use super::QualifiedName;

/// A relation mentioned by name, with its alias in this statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RelationReference {
    pub name: QualifiedName,
    pub alias: Option<String>,
}

/// One part of a column reference: a name, or `*`.
pub(super) type ColumnReferencePart = Option<String>;

/// The names a statement mentions.
#[derive(Debug, Default)]
pub(super) struct References {
    pub relations: Vec<RelationReference>,
    pub columns: Vec<Vec<ColumnReferencePart>>,
    pub functions: Vec<QualifiedName>,
    pub types: Vec<QualifiedName>,
    pub operators: Vec<QualifiedName>,
    pub operator_classes: Vec<QualifiedName>,
    /// Sequences named in a string argument of `nextval`, `setval` or `currval`.
    pub sequences: Vec<QualifiedName>,
    /// Relations named in a string cast to `regclass`.
    pub regclass_relations: Vec<QualifiedName>,
    /// Common table expressions of the statement. They are not excluded from
    /// `relations`: a CTE name hides a table of that name only in part of the
    /// statement, and recording a use too many is harmless.
    pub common_table_expressions: BTreeSet<String>,
    /// `set_config('search_path', ...)` (or a `set_config` whose setting is
    /// not a literal) was called.
    pub changes_search_path: bool,
}

impl References {
    /// Collect every reference in `statement`.
    pub fn collect(statement: &NodeEnum) -> References {
        let mut references = References::default();
        // Serializing plain data cannot fail; if it ever did, the caller
        // would still record the statement's own definitions.
        if let Ok(value) = serde_json::to_value(statement) {
            references.walk(&value);
        }
        references
    }

    fn walk(&mut self, value: &Value) {
        match value {
            Value::Object(map) => {
                self.recognise(map);
                for child in map.values() {
                    self.walk(child);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.walk(item)),
            _ => {}
        }
    }

    fn recognise(&mut self, map: &Map<String, Value>) {
        // RangeVar and TypeName are often embedded directly in a field rather
        // than wrapped in a node, so they are recognised by their fields.
        if map.contains_key("relname") && map.contains_key("relpersistence") {
            let name = text(map, "relname");
            if !name.is_empty() {
                let schema = text(map, "schemaname");
                let alias = map.get("alias").and_then(|alias| alias.get("aliasname")).and_then(Value::as_str);
                self.relations.push(RelationReference {
                    name: QualifiedName {
                        schema: (!schema.is_empty()).then(|| schema.to_owned()),
                        name: name.to_owned(),
                    },
                    alias: alias.filter(|alias| !alias.is_empty()).map(str::to_owned),
                });
            }
        }
        if map.contains_key("names")
            && map.contains_key("type_oid")
            && map.contains_key("pct_type")
            && let Some(name) = map.get("names").and_then(name_from_string_nodes)
        {
            self.types.push(name);
        }
        if let Some(function_call) = map.get("FuncCall")
            && let Some(name) = function_call.get("funcname").and_then(name_from_string_nodes)
        {
            let first_text_argument = function_call
                .get("args")
                .and_then(Value::as_array)
                .and_then(|arguments| arguments.first())
                .map(string_constant);
            match name.name.as_str() {
                "nextval" | "setval" | "currval" => {
                    if let Some(Some(sequence)) =
                        first_text_argument.as_ref().map(|text| text.as_deref().and_then(name_in_text))
                    {
                        self.sequences.push(sequence);
                    }
                }
                "set_config" => {
                    let setting = first_text_argument.flatten();
                    if setting.is_none_or(|setting| setting.eq_ignore_ascii_case("search_path")) {
                        self.changes_search_path = true;
                    }
                }
                _ => {}
            }
            self.functions.push(name);
        }
        if let Some(cast) = map.get("TypeCast")
            && let Some(type_name) =
                cast.get("type_name").and_then(|type_name| type_name.get("names")).and_then(name_from_string_nodes)
            && type_name.name == "regclass"
            && let Some(Some(relation)) =
                cast.get("arg").map(string_constant).map(|text| text.as_deref().and_then(name_in_text))
        {
            self.regclass_relations.push(relation);
        }
        if let Some(expression) = map.get("AExpr")
            && let Some(name) = expression.get("name").and_then(name_from_string_nodes)
        {
            self.operators.push(name);
        }
        if map.contains_key("opclass")
            && map.contains_key("ordering")
            && let Some(name) = map.get("opclass").and_then(name_from_string_nodes)
        {
            self.operator_classes.push(name);
        }
        if let Some(column_reference) = map.get("ColumnRef")
            && let Some(fields) = column_reference.get("fields").and_then(Value::as_array)
            && let Some(parts) = fields.iter().map(column_reference_part).collect::<Option<Vec<ColumnReferencePart>>>()
        {
            self.columns.push(parts);
        }
        if let Some(common_table_expression) = map.get("CommonTableExpr")
            && let Some(name) = common_table_expression.get("ctename").and_then(Value::as_str)
        {
            self.common_table_expressions.insert(name.to_owned());
        }
    }
}

fn text<'value>(map: &'value Map<String, Value>, key: &str) -> &'value str {
    map.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The text of a `String` node, `{"node": {"String": {"sval": ...}}}`.
pub(super) fn string_node_value(node: &Value) -> Option<&str> {
    node.get("node")?.get("String")?.get("sval")?.as_str()
}

/// `Some(None)` for `*`, `Some(Some(name))` for a name, `None` otherwise.
fn column_reference_part(node: &Value) -> Option<ColumnReferencePart> {
    if let Some(name) = string_node_value(node) {
        return Some(Some(name.to_owned()));
    }
    node.get("node")?.get("AStar").map(|_| None)
}

/// A qualified name from a list of `String` nodes (`[schema,] name`, or
/// `catalog, schema, name`).
fn name_from_string_nodes(nodes: &Value) -> Option<QualifiedName> {
    let parts: Option<Vec<&str>> = nodes.as_array()?.iter().map(string_node_value).collect();
    qualified_name_from_parts(&parts?)
}

/// `[name]`, `[schema, name]` or `[catalog, schema, name]`.
pub(super) fn qualified_name_from_parts<Part: AsRef<str>>(parts: &[Part]) -> Option<QualifiedName> {
    match parts {
        [name] => Some(QualifiedName::unqualified(name.as_ref())),
        [schema, name] | [_, schema, name] => Some(QualifiedName::qualified(schema.as_ref(), name.as_ref())),
        _ => None,
    }
}

/// The text of a string constant node, `{"node": {"AConst": {"val": {"Sval": ...}}}}`.
fn string_constant(node: &Value) -> Option<String> {
    node.get("node")?.get("AConst")?.get("val")?.get("Sval")?.get("sval")?.as_str().map(str::to_owned)
}

/// The object a string such as `'app.person'` or `'"MySeq"'` names, the way
/// PostgreSQL reads it: dot-separated parts, unquoted parts folded to lower
/// case, quoted ones kept.
fn name_in_text(text: &str) -> Option<QualifiedName> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut characters = text.trim().chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '"' if quoted && characters.peek() == Some(&'"') => {
                characters.next();
                current.push('"');
            }
            '"' => quoted = !quoted,
            '.' if !quoted => parts.push(std::mem::take(&mut current)),
            _ if quoted => current.push(character),
            _ => current.extend(character.to_lowercase()),
        }
    }
    parts.push(current);
    if parts.iter().any(String::is_empty) {
        return None;
    }
    qualified_name_from_parts(&parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_in_strings_are_read_like_postgresql() {
        assert_eq!(name_in_text("person_rid_seq"), Some(QualifiedName::unqualified("person_rid_seq")));
        assert_eq!(name_in_text("App.Person"), Some(QualifiedName::qualified("app", "person")));
        assert_eq!(name_in_text(r#""App"."My.Seq""#), Some(QualifiedName::qualified("App", "My.Seq")));
        assert_eq!(name_in_text(r#""a""b""#), Some(QualifiedName::unqualified(r#"a"b"#)));
        assert_eq!(name_in_text("a..b"), None);
    }
}

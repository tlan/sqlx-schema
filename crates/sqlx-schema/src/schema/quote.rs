//! Quoting identifiers and literals for rendered SQL, as PostgreSQL's
//! `quote_ident` and `quote_literal` do, without a server.

/// Keywords that cannot be used as plain identifiers (every category but
/// unreserved; `pg_get_keywords()` of PostgreSQL 16, plus the ones 17 and
/// 18 added). Quoting a word that would not need it is harmless; missing
/// one is not, so the list errs on the side of quoting.
#[rustfmt::skip]
const KEYWORDS: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric", "authorization", "between",
    "bigint", "binary", "bit", "boolean", "both", "case", "cast", "char", "character", "check", "coalesce",
    "collate", "collation", "column", "concurrently", "constraint", "create", "cross", "current_catalog",
    "current_date", "current_role", "current_schema", "current_time", "current_timestamp", "current_user", "dec",
    "decimal", "default", "deferrable", "desc", "distinct", "do", "else", "end", "except", "exists", "extract",
    "false", "fetch", "float", "for", "foreign", "freeze", "from", "full", "grant", "greatest", "group", "grouping",
    "having", "ilike", "in", "initially", "inner", "inout", "int", "integer", "intersect", "interval", "into", "is",
    "isnull", "join", "json", "json_array", "json_arrayagg", "json_exists", "json_object", "json_objectagg",
    "json_query", "json_scalar", "json_serialize", "json_table", "json_value", "lateral", "leading", "least", "left",
    "like", "limit", "localtime", "localtimestamp", "merge_action", "national", "natural", "nchar", "none",
    "normalize", "not", "notnull", "null", "nullif", "numeric", "offset", "on", "only", "or", "order", "out",
    "outer", "overlaps", "overlay", "placing", "position", "precision", "primary", "real", "references", "returning",
    "right", "row", "select", "session_user", "setof", "similar", "smallint", "some", "substring", "symmetric",
    "system_user", "table", "tablesample", "then", "time", "timestamp", "to", "trailing", "treat", "trim", "true",
    "union", "unique", "user", "using", "values", "varchar", "variadic", "verbose", "when", "where", "window",
    "with", "xmlattributes", "xmlconcat", "xmlelement", "xmlexists", "xmlforest", "xmlnamespaces", "xmlparse",
    "xmlpi", "xmlroot", "xmlserialize", "xmltable",
];

/// `name` as an SQL identifier: unchanged when it is a lower-case word that
/// is not a keyword, otherwise in double quotes.
pub(crate) fn identifier(name: &str) -> String {
    let plain = name.starts_with(|character: char| character.is_ascii_lowercase() || character == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_')
        && !KEYWORDS.contains(&name);
    if plain { name.to_owned() } else { always(name) }
}

/// `name` as PostgreSQL versions without some of [`KEYWORDS`] print it:
/// quoted only when it is not a lower-case word. A name read from one of
/// those (`format_type` on PostgreSQL 13 prints `public.json_table`) is in
/// this form or in [`identifier`]'s.
pub(crate) fn identifier_ignoring_keywords(name: &str) -> String {
    let plain = name.starts_with(|character: char| character.is_ascii_lowercase() || character == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_');
    if plain { name.to_owned() } else { always(name) }
}

/// `name` in double quotes.
pub(crate) fn always(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `text` as an SQL string literal (`E'...'` when it holds a backslash, so
/// it means the same whatever `standard_conforming_strings` is).
pub(crate) fn literal(text: &str) -> String {
    let quoted = text.replace('\'', "''");
    if text.contains('\\') { format!("E'{}'", quoted.replace('\\', "\\\\")) } else { format!("'{quoted}'") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_quoted_only_when_sql_needs_it() {
        assert_eq!(identifier("person"), "person");
        assert_eq!(identifier("_x1"), "_x1");
        assert_eq!(identifier("Person"), "\"Person\"");
        assert_eq!(identifier("user"), "\"user\"");
        assert_eq!(identifier("1st"), "\"1st\"");
        assert_eq!(identifier("a\"b"), "\"a\"\"b\"");
        assert_eq!(identifier("a$b"), "\"a$b\"");
        assert_eq!(identifier(""), "\"\"");
    }

    #[test]
    fn literals_escape_quotes_and_backslashes() {
        assert_eq!(literal("it's"), "'it''s'");
        assert_eq!(literal("a\\b"), "E'a\\\\b'");
    }
}

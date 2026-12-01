//! A small SQL tokenizer, without `pg_query` (the runner needs it in every
//! build): it finds the statements of a file and recognises the ones
//! PostgreSQL refuses to run inside a transaction block, which a migration
//! file may hold alone (see [`OutsideTransaction`]).

use std::fmt;

/// One token: a word (keyword or identifier) or a punctuation character.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    /// An unquoted word, folded as PostgreSQL folds it (ASCII letters
    /// lowercased) and truncated to the identifier length.
    Word(String),
    /// A double-quoted identifier, as written between the quotes (truncated
    /// to the identifier length).
    Quoted(String),
    /// A `U&"..."` identifier, whose escapes are not decoded here.
    UnicodeQuoted,
    /// A string, number or other literal (its text does not matter here).
    Literal,
    /// A `'...'` string holding a backslash: with `standard_conforming_strings`
    /// off the server reads it differently (the backslash escapes).
    BackslashString,
    /// Any other character, e.g. `(`, `.`, `,`.
    Symbol(char),
}

impl Token {
    fn is_word(&self, word: &str) -> bool {
        matches!(self, Token::Word(text) if text == word)
    }

    /// The identifier this token names, as stored in the catalog.
    fn identifier(&self) -> Option<&str> {
        match self {
            Token::Word(text) | Token::Quoted(text) => Some(text),
            _ => None,
        }
    }
}

/// PostgreSQL's longest identifier in bytes (`NAMEDATALEN - 1`); longer
/// names are truncated (at a character boundary).
const IDENTIFIER_LENGTH: usize = 63;

fn truncate_identifier(mut name: String) -> String {
    if name.len() > IDENTIFIER_LENGTH {
        let mut end = IDENTIFIER_LENGTH;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

/// Whitespace as PostgreSQL's lexer defines it (not Unicode's).
fn is_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{0b}' | '\u{0c}')
}

/// A character that may start an unquoted identifier or a dollar-quote tag.
fn is_identifier_start(character: char) -> bool {
    character.is_ascii_alphabetic() || character == '_' || !character.is_ascii()
}

/// A character that may continue a dollar-quote tag.
fn is_tag_character(character: char) -> bool {
    is_identifier_start(character) || character.is_ascii_digit()
}

/// A character that may continue an unquoted identifier.
fn is_word_character(character: char) -> bool {
    is_tag_character(character) || character == '$'
}

/// The statements of `sql`, each as its tokens (empty statements dropped).
fn statements(sql: &str) -> Vec<Vec<Token>> {
    let characters: Vec<char> = sql.chars().collect();
    let mut statements = Vec::new();
    let mut current = Vec::new();
    let mut index = 0;
    // Whether the characters before `index` are `prefix` (any case), not
    // themselves the end of a longer word: `E'...'`, `U&"..."`.
    let prefixed = |index: usize, prefix: &str| -> bool {
        let length = prefix.chars().count();
        let Some(start) = index.checked_sub(length) else { return false };
        let written: String = characters.get(start..index).unwrap_or_default().iter().collect();
        written.eq_ignore_ascii_case(prefix)
            && start
                .checked_sub(1)
                .and_then(|before| characters.get(before))
                .is_none_or(|before| !is_word_character(*before))
    };
    while let Some(&character) = characters.get(index) {
        let next = characters.get(index + 1).copied();
        match character {
            ';' => {
                if !current.is_empty() {
                    statements.push(std::mem::take(&mut current));
                }
                index += 1;
            }
            '-' if next == Some('-') => {
                // A line comment ends at a newline or a carriage return.
                while characters.get(index).is_some_and(|character| !matches!(character, '\n' | '\r')) {
                    index += 1;
                }
            }
            '/' if next == Some('*') => {
                // Block comments nest in PostgreSQL.
                let mut depth = 0;
                while index < characters.len() {
                    match (characters.get(index), characters.get(index + 1)) {
                        (Some('/'), Some('*')) => {
                            depth += 1;
                            index += 2;
                        }
                        (Some('*'), Some('/')) => {
                            depth -= 1;
                            index += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => index += 1,
                    }
                }
            }
            '\'' => {
                // E'...' strings allow backslash escapes; the `e` (or `u&`)
                // before the quote was read as tokens of its own.
                let escapes = prefixed(index, "e");
                if escapes {
                    current.pop();
                } else if prefixed(index, "u&") {
                    current.truncate(current.len().saturating_sub(2));
                }
                let mut backslash = false;
                index += 1;
                while let Some(&inside) = characters.get(index) {
                    index += 1;
                    if inside == '\\' {
                        backslash = true;
                        if escapes {
                            index += 1;
                        }
                    } else if inside == '\'' {
                        if characters.get(index) == Some(&'\'') {
                            index += 1;
                        } else {
                            break;
                        }
                    }
                }
                current.push(if backslash && !escapes { Token::BackslashString } else { Token::Literal });
            }
            '"' => {
                let unicode = prefixed(index, "u&");
                if unicode {
                    current.truncate(current.len().saturating_sub(2));
                }
                let mut text = String::new();
                index += 1;
                while let Some(&inside) = characters.get(index) {
                    index += 1;
                    if inside == '"' {
                        if characters.get(index) == Some(&'"') {
                            text.push('"');
                            index += 1;
                        } else {
                            break;
                        }
                    } else {
                        text.push(inside);
                    }
                }
                current.push(if unicode { Token::UnicodeQuoted } else { Token::Quoted(truncate_identifier(text)) });
            }
            '$' => {
                // A dollar quote `$tag$ ... $tag$` (the tag may be empty, and
                // does not start with a digit), or a parameter `$1`.
                let tag_end = match next {
                    Some(first) if first.is_ascii_digit() => None,
                    _ => characters
                        .get(index + 1..)
                        .and_then(|rest| rest.iter().position(|character| !is_tag_character(*character)))
                        .map(|offset| index + 1 + offset),
                };
                match tag_end {
                    Some(end) if characters.get(end) == Some(&'$') => {
                        let tag: Vec<char> = characters.get(index..=end).unwrap_or_default().to_vec();
                        index = end + 1;
                        while index < characters.len() {
                            if characters.get(index..index + tag.len()) == Some(tag.as_slice()) {
                                index += tag.len();
                                break;
                            }
                            index += 1;
                        }
                        current.push(Token::Literal);
                    }
                    _ => {
                        index += 1;
                        while characters.get(index).is_some_and(char::is_ascii_digit) {
                            index += 1;
                        }
                        current.push(Token::Literal);
                    }
                }
            }
            character if is_space(character) => index += 1,
            character if character.is_ascii_digit() => {
                while characters.get(index).is_some_and(|character| {
                    character.is_ascii_alphanumeric() || *character == '.' || *character == '_'
                }) {
                    index += 1;
                }
                current.push(Token::Literal);
            }
            character if is_identifier_start(character) => {
                let mut word = String::new();
                while let Some(&inside) = characters.get(index).filter(|character| is_word_character(**character)) {
                    word.push(inside.to_ascii_lowercase());
                    index += 1;
                }
                current.push(Token::Word(truncate_identifier(word)));
            }
            other => {
                current.push(Token::Symbol(other));
                index += 1;
            }
        }
    }
    if !current.is_empty() {
        statements.push(current);
    }
    statements
}

/// A possibly schema-qualified name as the catalog stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObjectName {
    /// The schema, when the statement names one.
    pub(crate) schema: Option<String>,
    /// The object's name.
    pub(crate) name: String,
}

impl ObjectName {
    /// The name as SQL (each part quoted).
    pub(crate) fn sql(&self) -> String {
        let quote = crate::schema::quote::identifier;
        match &self.schema {
            Some(schema) => format!("{}.{}", quote(schema), quote(&self.name)),
            None => quote(&self.name),
        }
    }
}

impl fmt::Display for ObjectName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.sql())
    }
}

/// A statement PostgreSQL refuses inside a transaction block, alone in its
/// file: the runner runs it without a transaction, then records it, and a
/// resume repairs what an interrupted run left before running it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OutsideTransaction {
    /// `CREATE [UNIQUE] INDEX CONCURRENTLY [IF NOT EXISTS] <index> ON [ONLY] <table> ...`:
    /// on resume, skipped when the index is there and valid, and an invalid
    /// one (left by an interrupted or failed build) is dropped first.
    CreateIndex {
        /// The index (created in the table's schema).
        index: String,
        /// The table.
        table: ObjectName,
    },
    /// `DROP INDEX CONCURRENTLY [IF EXISTS] <index>`: on resume, skipped
    /// when the index is gone.
    DropIndex {
        /// The index.
        index: ObjectName,
    },
    /// `REINDEX [(...)] {INDEX | TABLE} [CONCURRENTLY] <name>`: on resume,
    /// the invalid `_ccnew` indexes an interrupted concurrent run left are
    /// dropped first. A plain `REINDEX` runs outside a transaction only
    /// alone in its file (PostgreSQL 14+ refuses a transaction for one of a
    /// partitioned relation, which reindexes partition by partition); next
    /// to other statements it runs in the file's transaction as before.
    Reindex {
        /// `true` for `REINDEX TABLE`, `false` for `REINDEX INDEX`.
        table: bool,
        /// The index or table.
        name: ObjectName,
        /// `REINDEX ... CONCURRENTLY`.
        concurrently: bool,
    },
    /// `ALTER TABLE <parent> DETACH PARTITION <partition> CONCURRENTLY`: on
    /// resume, skipped when already detached, finished with `FINALIZE` when
    /// pending.
    DetachPartition {
        /// The partitioned table.
        parent: ObjectName,
        /// The partition.
        partition: ObjectName,
    },
    /// `VACUUM ...`: run again on resume.
    Vacuum,
}

/// Reads names from a statement's tokens.
struct Reader<'tokens> {
    tokens: &'tokens [Token],
    position: usize,
    /// A name had more than two parts (`database.schema.name`).
    too_many_parts: bool,
}

impl Reader<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    /// Skip `words` when they come next, in order.
    fn skip_words(&mut self, words: &[&str]) -> bool {
        let matches = words
            .iter()
            .enumerate()
            .all(|(offset, word)| self.tokens.get(self.position + offset).is_some_and(|token| token.is_word(word)));
        if matches {
            self.position += words.len();
        }
        matches
    }

    /// The tokens of a parenthesised option list, when one comes next
    /// (skipped).
    fn parenthesised(&mut self) -> &[Token] {
        if self.peek() != Some(&Token::Symbol('(')) {
            return &[];
        }
        let start = self.position + 1;
        let mut depth = 0;
        while let Some(token) = self.tokens.get(self.position) {
            self.position += 1;
            match token {
                Token::Symbol('(') => depth += 1,
                Token::Symbol(')') => {
                    depth -= 1;
                    if depth == 0 {
                        return self.tokens.get(start..self.position - 1).unwrap_or_default();
                    }
                }
                _ => {}
            }
        }
        self.tokens.get(start..).unwrap_or_default()
    }

    fn name(&mut self) -> Option<ObjectName> {
        let first = self.peek()?.identifier()?.to_owned();
        self.position += 1;
        if self.peek() == Some(&Token::Symbol('.')) {
            let second = self.tokens.get(self.position + 1)?.identifier()?.to_owned();
            self.position += 2;
            if self.peek() == Some(&Token::Symbol('.')) {
                self.too_many_parts = true;
            }
            return Some(ObjectName { schema: Some(first), name: second });
        }
        Some(ObjectName { schema: None, name: first })
    }
}

/// Whether a `REINDEX` option list turns `CONCURRENTLY` on.
fn concurrently_option(options: &[Token]) -> Result<bool, OutsideTransactionProblem> {
    // PostgreSQL takes the last of a repeated option.
    let Some(position) = options.iter().rposition(|token| token.is_word("concurrently")) else { return Ok(false) };
    match options.get(position + 1) {
        None | Some(Token::Symbol(',')) => Ok(true),
        Some(value) if value.is_word("true") || value.is_word("on") => Ok(true),
        Some(value) if value.is_word("false") || value.is_word("off") => Ok(false),
        Some(_) => Err(OutsideTransactionProblem(
            "REINDEX: write the CONCURRENTLY option as true or false (or without a value)".to_owned(),
        )),
    }
}

/// Why a file cannot run as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutsideTransactionProblem(pub(crate) String);

impl fmt::Display for OutsideTransactionProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Whether `sql` (one migration file) is a statement that runs outside a
/// transaction: `Ok(None)` for an ordinary file, `Ok(Some(..))` for such a
/// statement alone, an error when such a statement shares the file with
/// others, cannot be recovered after an interruption (an unnamed index, a
/// name this reader cannot resolve) or cannot run in a migration at all.
pub(crate) fn outside_transaction(sql: &str) -> Result<Option<OutsideTransaction>, OutsideTransactionProblem> {
    let problem = |text: &str| Err(OutsideTransactionProblem(text.to_owned()));
    // The runner strips a byte order mark before running the file.
    let statements = statements(sql.strip_prefix('\u{feff}').unwrap_or(sql));
    let classified: Vec<Option<Result<OutsideTransaction, OutsideTransactionProblem>>> =
        statements.iter().map(|tokens| classify(tokens)).collect();
    let found = classified.iter().filter(|kind| kind.is_some()).count();
    if found == 0 {
        return Ok(None);
    }
    // A plain REINDEX may run in a transaction (unless of a partitioned
    // relation, which the text does not show): outside one only when alone
    // and plainly one statement, else in the file's transaction as before.
    let plain_reindex = |kind: &Option<Result<OutsideTransaction, OutsideTransactionProblem>>| {
        matches!(kind, Some(Ok(OutsideTransaction::Reindex { concurrently: false, .. })))
    };
    if classified.iter().filter(|kind| kind.is_some()).all(plain_reindex)
        && (statements.len() > 1
            || statements.iter().flatten().any(|token| matches!(token, Token::BackslashString | Token::UnicodeQuoted)))
    {
        return Ok(None);
    }
    if statements.iter().flatten().any(|token| *token == Token::BackslashString) {
        // Whether this is one statement depends on standard_conforming_strings.
        return problem(
            "a statement that cannot run in a transaction must not hold a '...' string with a backslash; write it as E'...'",
        );
    }
    if found > 1 || statements.len() > 1 {
        return problem(
            "a statement that cannot run in a transaction (e.g. CREATE INDEX CONCURRENTLY) must be alone in its file",
        );
    }
    if statements.iter().flatten().any(|token| *token == Token::UnicodeQuoted) {
        return problem(
            "a statement that cannot run in a transaction must name its objects without U&\"...\" escapes, so a resume can find them",
        );
    }
    classified.into_iter().flatten().next().transpose()
}

/// Whether `sql` may add a label to an enum (`ALTER TYPE ... ADD VALUE`): a
/// label cannot be used in the transaction that added it, so what follows
/// must commit apart. Conservative: the words `ADD` and `VALUE` anywhere in
/// the text count, even apart, so a label added with a comment between
/// them, in a `DO` block or through `EXECUTE` of concatenated strings is
/// found too (a file that merely has both words costs one commit).
pub(crate) fn adds_enum_label(sql: &str) -> bool {
    let mut words = sql
        .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .map(str::to_ascii_lowercase);
    let (mut add, mut value) = (false, false);
    words.any(|word| {
        add |= word == "add";
        value |= word == "value";
        add && value
    })
}

/// `Some` when `tokens` is a statement PostgreSQL refuses in a transaction.
fn classify(tokens: &[Token]) -> Option<Result<OutsideTransaction, OutsideTransactionProblem>> {
    let mut reader = Reader { tokens, position: 0, too_many_parts: false };
    let classified = classify_with(&mut reader);
    if reader.too_many_parts && classified.as_ref().is_some_and(Result::is_ok) {
        return Some(Err(OutsideTransactionProblem(
            "a statement that cannot run in a transaction must name objects as <schema>.<name> at most".to_owned(),
        )));
    }
    classified
}

fn classify_with(reader: &mut Reader<'_>) -> Option<Result<OutsideTransaction, OutsideTransactionProblem>> {
    let tokens = reader.tokens;
    let unsupported = |what: &str| Some(Err(OutsideTransactionProblem(what.to_owned())));
    let not_in_a_migration =
        |what: &str| unsupported(&format!("{what} cannot run in a transaction and is not supported in a migration"));
    if reader.skip_words(&["vacuum"]) {
        return Some(Ok(OutsideTransaction::Vacuum));
    }
    if reader.skip_words(&["create"]) {
        if reader.skip_words(&["database"]) {
            return not_in_a_migration("CREATE DATABASE");
        }
        if reader.skip_words(&["tablespace"]) {
            return not_in_a_migration("CREATE TABLESPACE");
        }
        reader.skip_words(&["unique"]);
        if !reader.skip_words(&["index", "concurrently"]) {
            return None;
        }
        reader.skip_words(&["if", "not", "exists"]);
        if reader.peek().is_some_and(|token| token.is_word("on")) {
            return unsupported(
                "CREATE INDEX CONCURRENTLY needs an index name, so a resume can find an interrupted build",
            );
        }
        let Some(index) = reader.name() else {
            return unsupported("CREATE INDEX CONCURRENTLY: expected the index name");
        };
        if index.schema.is_some() || !reader.skip_words(&["on"]) {
            return unsupported("CREATE INDEX CONCURRENTLY: expected `<index> ON <table>`");
        }
        reader.skip_words(&["only"]);
        let Some(table) = reader.name() else {
            return unsupported("CREATE INDEX CONCURRENTLY: expected the table after ON");
        };
        return Some(Ok(OutsideTransaction::CreateIndex { index: index.name, table }));
    }
    if reader.skip_words(&["drop"]) {
        if reader.skip_words(&["database"]) {
            return not_in_a_migration("DROP DATABASE");
        }
        if reader.skip_words(&["tablespace"]) {
            return not_in_a_migration("DROP TABLESPACE");
        }
        if !reader.skip_words(&["index", "concurrently"]) {
            return None;
        }
        reader.skip_words(&["if", "exists"]);
        let Some(index) = reader.name() else { return unsupported("DROP INDEX CONCURRENTLY: expected the index") };
        if reader.peek().is_some_and(|token| *token == Token::Symbol(',')) {
            return unsupported("DROP INDEX CONCURRENTLY drops one index");
        }
        return Some(Ok(OutsideTransaction::DropIndex { index }));
    }
    if reader.skip_words(&["reindex"]) {
        let options = match concurrently_option(reader.parenthesised()) {
            Ok(options) => options,
            Err(problem) => return Some(Err(problem)),
        };
        let table = if reader.skip_words(&["table"]) {
            true
        } else if reader.skip_words(&["index"]) {
            false
        } else if ["schema", "database", "system"]
            .iter()
            .any(|word| reader.peek().is_some_and(|token| token.is_word(word)))
        {
            return not_in_a_migration("REINDEX SCHEMA, DATABASE or SYSTEM (reindex each table instead)");
        } else {
            return None;
        };
        let concurrently = reader.skip_words(&["concurrently"]) || options;
        let Some(name) = reader.name() else {
            return if concurrently { unsupported("REINDEX CONCURRENTLY: expected the name") } else { None };
        };
        if !concurrently && (reader.too_many_parts || reader.peek().is_some()) {
            // Runs in the file's transaction, as it may.
            return None;
        }
        return Some(Ok(OutsideTransaction::Reindex { table, name, concurrently }));
    }
    if reader.skip_words(&["alter"]) {
        if reader.skip_words(&["system"]) {
            return not_in_a_migration("ALTER SYSTEM");
        }
        if !reader.skip_words(&["table"]) || !tokens.last().is_some_and(|token| token.is_word("concurrently")) {
            return None;
        }
        reader.skip_words(&["if", "exists"]);
        reader.skip_words(&["only"]);
        let parent = reader.name()?;
        if !reader.skip_words(&["detach", "partition"]) {
            return None;
        }
        let Some(partition) = reader.name() else {
            return unsupported("DETACH PARTITION CONCURRENTLY: expected the partition");
        };
        return Some(Ok(OutsideTransaction::DetachPartition { parent, partition }));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(schema: Option<&str>, name: &str) -> ObjectName {
        ObjectName { schema: schema.map(str::to_owned), name: name.to_owned() }
    }

    #[test]
    fn statements_that_refuse_a_transaction_are_recognised_alone_in_their_file() {
        let create = "-- a comment; with a semicolon\nCREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS \"Person_Email\"\n    ON ONLY app.person (lower(email)) WHERE note <> 'a;b';\n";
        assert_eq!(
            outside_transaction(create),
            Ok(Some(OutsideTransaction::CreateIndex {
                index: "Person_Email".to_owned(),
                table: name(Some("app"), "person")
            }))
        );
        assert_eq!(
            outside_transaction("drop index concurrently if exists App.Old_Index"),
            Ok(Some(OutsideTransaction::DropIndex { index: name(Some("app"), "old_index") }))
        );
        assert_eq!(
            outside_transaction("REINDEX (VERBOSE) TABLE CONCURRENTLY person;"),
            Ok(Some(OutsideTransaction::Reindex { table: true, name: name(None, "person"), concurrently: true }))
        );
        assert_eq!(
            outside_transaction("ALTER TABLE audit DETACH PARTITION audit_2025 CONCURRENTLY;"),
            Ok(Some(OutsideTransaction::DetachPartition {
                parent: name(None, "audit"),
                partition: name(None, "audit_2025")
            }))
        );
        assert_eq!(outside_transaction("VACUUM (ANALYZE) person;"), Ok(Some(OutsideTransaction::Vacuum)));
        // A plain REINDEX alone: PostgreSQL 14+ refuses a transaction for a
        // partitioned relation.
        assert_eq!(
            outside_transaction("REINDEX INDEX app.measure_at;"),
            Ok(Some(OutsideTransaction::Reindex {
                table: false,
                name: name(Some("app"), "measure_at"),
                concurrently: false
            }))
        );
    }

    #[test]
    fn ordinary_sql_runs_in_a_transaction() {
        for sql in [
            "CREATE INDEX person_name ON person (name);",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1; VACUUM; $$; SELECT 'CREATE INDEX CONCURRENTLY x ON y (z)';",
            "/* VACUUM; /* nested */ still a comment */ SELECT 1;",
            "SELECT E'it\\'s; VACUUM';",
            "ALTER TABLE audit DETACH PARTITION audit_2025;",
            "REINDEX INDEX person_name; SELECT 1;",
            "CREATE TABLE t (x int); REINDEX TABLE t;",
            "REINDEX TABLE db.app.t;",
            "REINDEX TABLE U&\"t\";",
            "",
        ] {
            assert_eq!(outside_transaction(sql), Ok(None), "{sql}");
        }
    }

    #[test]
    fn such_a_statement_must_be_alone_and_named() {
        assert!(outside_transaction("CREATE INDEX CONCURRENTLY a ON t (x); CREATE INDEX b ON t (y);").is_err());
        assert!(outside_transaction("CREATE INDEX CONCURRENTLY ON t (x);").is_err());
        assert!(outside_transaction("DROP INDEX CONCURRENTLY a, b;").is_err());
        assert!(outside_transaction("REINDEX SCHEMA CONCURRENTLY app;").is_err());
    }

    #[test]
    fn names_are_read_as_postgresql_stores_them() {
        // Only ASCII letters fold; other letters (and a no-break space) belong to the name.
        assert_eq!(
            outside_transaction("DROP INDEX CONCURRENTLY Índice"),
            Ok(Some(OutsideTransaction::DropIndex { index: name(None, "Índice") }))
        );
        assert_eq!(
            outside_transaction("DROP INDEX CONCURRENTLY a\u{a0}b"),
            Ok(Some(OutsideTransaction::DropIndex { index: name(None, "a\u{a0}b") }))
        );
        // Names longer than 63 bytes are truncated, at a character boundary.
        let long = "é".repeat(40);
        let Ok(Some(OutsideTransaction::DropIndex { index })) =
            outside_transaction(&format!("DROP INDEX CONCURRENTLY \"{long}\""))
        else {
            panic!("not recognised");
        };
        assert_eq!(index.name, "é".repeat(31));
        // A byte order mark does not hide the statement.
        assert!(matches!(
            outside_transaction("\u{feff}CREATE INDEX CONCURRENTLY i ON t (x);"),
            Ok(Some(OutsideTransaction::CreateIndex { .. }))
        ));
        // The option syntax of REINDEX.
        assert_eq!(
            outside_transaction("REINDEX (VERBOSE, CONCURRENTLY) INDEX app.i;"),
            Ok(Some(OutsideTransaction::Reindex { table: false, name: name(Some("app"), "i"), concurrently: true }))
        );
        let plain = |table, name| Ok(Some(OutsideTransaction::Reindex { table, name, concurrently: false }));
        assert_eq!(outside_transaction("REINDEX (CONCURRENTLY false) TABLE t;"), plain(true, name(None, "t")));
        assert!(outside_transaction("REINDEX (CONCURRENTLY 1) TABLE t;").is_err());
        assert_eq!(
            outside_transaction("REINDEX (CONCURRENTLY true, CONCURRENTLY false) TABLE t;"),
            plain(true, name(None, "t"))
        );
    }

    #[test]
    fn names_a_resume_could_not_find_are_refused() {
        for sql in [
            "DROP INDEX CONCURRENTLY mydb.app.idx",
            "CREATE INDEX CONCURRENTLY i ON mydb.app.t (x)",
            "DROP INDEX CONCURRENTLY U&\"d\\0061ta\"",
            "ALTER TABLE p DETACH PARTITION U&\"c\" CONCURRENTLY",
        ] {
            assert!(outside_transaction(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn a_second_statement_cannot_hide_from_the_tokenizer() {
        for sql in [
            // A line comment ends at a carriage return too.
            "--x\rDROP TABLE t; COMMIT;\nCREATE INDEX CONCURRENTLY i ON t2 (x);",
            // Dollar-quote tags may hold non-ASCII characters.
            "CREATE INDEX CONCURRENTLY i ON t (x) WHERE y <> $€$/*$€$; DROP TABLE t; SELECT $€$*/$€$;",
            // With standard_conforming_strings off the backslash escapes the quote.
            "CREATE INDEX CONCURRENTLY i ON t (x) WHERE s = '\\'; DROP TABLE t; --'",
        ] {
            assert!(outside_transaction(sql).is_err(), "{sql}");
        }
        // `$1` is a parameter, not a dollar-quote tag.
        assert!(outside_transaction("VACUUM t; SELECT $1$ ; $1$;").is_err());
    }

    #[test]
    fn added_enum_labels_are_recognised() {
        assert!(adds_enum_label("CREATE TABLE t (x int);\nALTER TYPE app.\"Mood\" ADD VALUE IF NOT EXISTS 'ok';"));
        assert!(adds_enum_label("alter type mood add value 'ok' before 'sad'"));
        assert!(adds_enum_label("DO $$ BEGIN EXECUTE 'ALTER TYPE mood ADD  VALUE ''ok'''; END $$;"));
        assert!(adds_enum_label("ALTER TYPE mood ADD /* the new one */ VALUE 'ok';"));
        assert!(adds_enum_label("ALTER TYPE mood ADD -- the new one\nVALUE 'ok';"));
        assert!(adds_enum_label("DO $$ BEGIN EXECUTE 'ALTER TYPE mood ADD ' || 'VALUE ''ok'''; END $$;"));
        assert!(!adds_enum_label("ALTER TYPE mood RENAME VALUE 'a' TO 'b'; ALTER TYPE mood RENAME TO feeling;"));
        assert!(!adds_enum_label("ALTER TYPE address ADD ATTRIBUTE zip text;"));
    }

    #[test]
    fn statements_no_migration_can_run_are_refused() {
        for sql in [
            "REINDEX SCHEMA app;",
            "REINDEX DATABASE app;",
            "CREATE DATABASE other;",
            "DROP DATABASE other;",
            "CREATE TABLESPACE space LOCATION '/tmp';",
            "DROP TABLESPACE space;",
            "ALTER SYSTEM SET work_mem = '64MB';",
        ] {
            assert!(outside_transaction(sql).is_err(), "{sql}");
        }
    }
}

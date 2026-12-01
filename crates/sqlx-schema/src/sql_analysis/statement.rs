//! Turning parsed statements into definitions and uses.

use std::collections::BTreeSet;

use pg_query::protobuf::{
    AlterTableType, ColumnDef, ConstrType, Constraint, DropBehavior, Node, ObjectType, RangeVar, VariableSetKind,
};
use pg_query::{NodeEnum, protobuf};

use super::references::{References, qualified_name_from_parts};
use super::{
    Change, Definition, MigrationAnalysis, QualifiedName, SqlObject, TRANSACTION_CONTROL, UNNAMED, UnanalysedStatement,
};

/// Why a `CASCADE` makes a statement unanalysed.
const CASCADE: &str = "CASCADE also drops the objects that depend on it, which are not known statically";

/// Column types for which PostgreSQL creates a sequence.
const SERIAL_TYPES: [&str; 6] = ["serial", "serial4", "bigserial", "serial8", "smallserial", "serial2"];

/// `SET`: only a change of the search path matters, and it is not analysed.
/// `RESET search_path` returns to the search path every file starts with
/// (the runner resets it before each), the one the analysis assumes; a
/// squash puts it between the files it merges.
fn set_variable(set: &protobuf::VariableSetStmt) -> Outcome {
    let resets_search_path = set.name == "search_path" && set.kind == VariableSetKind::VarReset as i32;
    let changes_search_path =
        (set.name == "search_path" && !resets_search_path) || (set.kind == VariableSetKind::VarResetAll as i32);
    if changes_search_path {
        Err("changing search_path changes how names resolve; not analysed".to_owned())
    } else {
        Ok(())
    }
}

/// Schemas whose objects belong to PostgreSQL itself; never defined by a migration.
const SYSTEM_SCHEMAS: [&str; 2] = ["pg_catalog", "information_schema"];

/// Accumulates the analysis of one migration, statement by statement.
#[derive(Debug, Default)]
pub(super) struct Collector {
    defines: BTreeSet<Definition>,
    uses: BTreeSet<SqlObject>,
    unanalysed: Vec<UnanalysedStatement>,
    common_table_expressions: BTreeSet<String>,
}

impl Collector {
    /// The analysis; objects the migration defines itself are not listed
    /// as used.
    pub fn finish(self) -> MigrationAnalysis {
        let defined: BTreeSet<&SqlObject> = self.defines.iter().map(|definition| &definition.object).collect();
        let uses = self.uses.iter().filter(|object| !defined.contains(object)).cloned().collect();
        MigrationAnalysis {
            defines: self.defines,
            uses,
            unanalysed: self.unanalysed,
            common_table_expressions: self.common_table_expressions,
        }
    }

    fn unanalysed(&mut self, file_name: &str, line: usize, reason: impl Into<String>) {
        self.unanalysed.push(UnanalysedStatement { file_name: file_name.to_owned(), line, reason: reason.into() });
    }
}

/// One SQL file's name and text (without a byte order mark).
struct SqlText {
    file_name: String,
    sql: String,
}

/// Statements parsed from the part of a file starting at `offset`.
struct ParsedPiece {
    offset: usize,
    statements: Vec<protobuf::RawStmt>,
}

impl Collector {
    /// Analyse every statement of one SQL file.
    pub(super) fn analyse_file(&mut self, file_name: &str, sql: &str) {
        // A leading UTF-8 byte order mark is not SQL (the executor strips it too).
        let file =
            SqlText { file_name: file_name.to_owned(), sql: sql.strip_prefix('\u{feff}').unwrap_or(sql).to_owned() };
        match pg_query::parse(&file.sql, pg_query::ParserOptions::DEFAULT) {
            Ok(parsed) => self.analyse_piece(&file, ParsedPiece { offset: 0, statements: parsed.protobuf.stmts }),
            // One bad statement makes the whole file fail to parse; split the
            // file and analyse what can be parsed.
            Err(_) => self.analyse_statement_by_statement(&file),
        }
    }

    fn analyse_statement_by_statement(&mut self, file: &SqlText) {
        let pieces = match pg_query::split_with_scanner(&file.sql) {
            Ok(pieces) => pieces,
            Err(error) => {
                self.unanalysed(&file.file_name, 1, format!("cannot split the file into statements: {error}"));
                return;
            }
        };
        for piece in pieces {
            let offset = piece.as_ptr() as usize - file.sql.as_ptr() as usize;
            match pg_query::parse(piece, pg_query::ParserOptions::DEFAULT) {
                Ok(parsed) => self.analyse_piece(file, ParsedPiece { offset, statements: parsed.protobuf.stmts }),
                Err(error) => self.unanalysed(
                    &file.file_name,
                    line_of(&file.sql, offset),
                    format!("PostgreSQL's parser rejects it: {error}"),
                ),
            }
        }
    }

    fn analyse_piece(&mut self, file: &SqlText, piece: ParsedPiece) {
        for raw in &piece.statements {
            let line = line_of(&file.sql, piece.offset + usize::try_from(raw.stmt_location).unwrap_or_default());
            let Some(statement) = raw.stmt.as_ref().and_then(|node| node.node.as_ref()) else { continue };
            let mut analysis = StatementAnalysis::new(statement);
            let outcome = analysis.analyse(statement).and_then(|()| {
                if analysis.references.changes_search_path {
                    Err("set_config('search_path', ...) changes how names resolve; not analysed".to_owned())
                } else {
                    Ok(())
                }
            });
            // What is known is kept even for a statement that is not fully
            // understood (e.g. a function whose body is opaque still creates the
            // function): it can only add dependencies, never hide one.
            analysis.add_generic_uses();
            self.uses.extend(analysis.uses);
            self.common_table_expressions.extend(std::mem::take(&mut analysis.references.common_table_expressions));
            self.defines.extend(analysis.defines);
            if let Err(reason) = outcome {
                self.unanalysed(&file.file_name, line, reason);
            }
        }
    }
}

/// The 1-based line of the first character at or after `offset` that is not
/// whitespace or part of a comment.
fn line_of(sql: &str, offset: usize) -> usize {
    let mut position = offset.min(sql.len());
    loop {
        let rest = &sql[position..];
        let trimmed = rest.trim_start();
        position += rest.len() - trimmed.len();
        if trimmed.starts_with("--") {
            position += trimmed.find('\n').map_or(trimmed.len(), |end| end + 1);
        } else if trimmed.starts_with("/*") {
            position += trimmed.find("*/").map_or(trimmed.len(), |end| end + 2);
        } else {
            break;
        }
    }
    sql[..position].matches('\n').count() + 1
}

/// The relation (or composite type) an ALTER TABLE changes.
struct AlterTarget {
    name: QualifiedName,
    /// `ALTER TYPE ... ADD ATTRIBUTE` and friends are parsed as ALTER TABLE.
    is_type: bool,
}

/// The definitions and uses of one statement.
struct StatementAnalysis {
    references: References,
    defines: BTreeSet<Definition>,
    uses: BTreeSet<SqlObject>,
}

type Outcome = Result<(), String>;

impl StatementAnalysis {
    fn new(statement: &NodeEnum) -> Self {
        StatementAnalysis {
            references: References::collect(statement),
            defines: BTreeSet::new(),
            uses: BTreeSet::new(),
        }
    }

    fn define(&mut self, object: SqlObject, change: Change) {
        self.defines.insert(Definition { object, change });
    }

    fn uses(&mut self, object: SqlObject) {
        self.uses.insert(object);
    }

    /// What `statement` defines and uses; `Err` names what is not understood.
    fn analyse(&mut self, statement: &NodeEnum) -> Outcome {
        match statement {
            // Relations and their parts.
            NodeEnum::CreateStmt(create) => self.create_table(create),
            NodeEnum::CreateTableAsStmt(create) => self.create_table_as(create),
            NodeEnum::ViewStmt(view) => self.create_view(view),
            NodeEnum::IndexStmt(index) => self.create_index(index),
            NodeEnum::AlterTableStmt(alter) => self.alter_table(alter),
            NodeEnum::CreateSeqStmt(sequence) => self.sequence(&sequence.sequence, &sequence.options, Change::Create),
            NodeEnum::AlterSeqStmt(sequence) => self.sequence(&sequence.sequence, &sequence.options, Change::Alter),
            // Any kind of object.
            NodeEnum::RenameStmt(rename) => self.rename(rename),
            NodeEnum::DropStmt(drop) => self.drop(drop),
            NodeEnum::CommentStmt(comment) => self.comment(comment),
            NodeEnum::GrantStmt(grant) => self.grant(grant),
            // Schemas, extensions, types and functions.
            NodeEnum::CreateSchemaStmt(schema) => self.create_schema(schema),
            NodeEnum::CreateExtensionStmt(extension) => self.create_extension(extension),
            NodeEnum::AlterExtensionStmt(extension) => {
                self.define(SqlObject::Extension(extension.extname.clone()), Change::Alter);
                Ok(())
            }
            NodeEnum::CreateEnumStmt(create) => self.define_type(&create.type_name, Change::Create),
            NodeEnum::AlterEnumStmt(alter) => self.alter_enum(alter),
            NodeEnum::CreateDomainStmt(create) => self.define_type(&create.domainname, Change::Create),
            NodeEnum::CompositeTypeStmt(create) => self.create_composite_type(create),
            NodeEnum::CreateFunctionStmt(function) => self.create_function(function),
            // Data.
            NodeEnum::InsertStmt(insert) => self.insert(insert),
            NodeEnum::UpdateStmt(update) => self.update(update),
            NodeEnum::CopyStmt(copy) => {
                self.copy(copy);
                Ok(())
            }
            NodeEnum::MergeStmt(merge) => self.merge(merge),
            NodeEnum::SelectStmt(select) => {
                self.select(select);
                Ok(())
            }
            // Statements whose every effect is a use found by the generic walk.
            NodeEnum::DeleteStmt(_) | NodeEnum::TruncateStmt(_) | NodeEnum::LockStmt(_) => Ok(()),
            // Statements that are not analysed.
            NodeEnum::VariableSetStmt(set) => set_variable(set),
            NodeEnum::DoStmt(_) => Err("the body of a DO block is not analysed".to_owned()),
            NodeEnum::TransactionStmt(_) => Err(TRANSACTION_CONTROL.to_owned()),
            other => Err(format!("{} statements are not analysed", statement_kind(other))),
        }
    }

    // ----- relations ---------------------------------------------------------

    fn create_table_as(&mut self, create: &protobuf::CreateTableAsStmt) -> Outcome {
        let relation =
            create.into.as_ref().and_then(|into| into.rel.as_ref()).ok_or("CREATE TABLE AS without a name")?;
        let name = relation_name(relation);
        let object = if create.objtype == ObjectType::ObjectMatview as i32 {
            SqlObject::View(name)
        } else {
            SqlObject::Table(name)
        };
        self.define(object, Change::Create);
        Ok(())
    }

    fn create_view(&mut self, view: &protobuf::ViewStmt) -> Outcome {
        let relation = view.view.as_ref().ok_or("CREATE VIEW without a name")?;
        self.define(SqlObject::View(relation_name(relation)), Change::Create);
        Ok(())
    }

    fn create_index(&mut self, index: &protobuf::IndexStmt) -> Outcome {
        let relation = index.relation.as_ref().ok_or("CREATE INDEX without a table")?;
        let table = relation_name(relation);
        // An index changes the table (e.g. what ON CONFLICT can use);
        // an unnamed one gets a name from PostgreSQL.
        self.define(SqlObject::Table(table.clone()), Change::Alter);
        let name = if index.idxname.is_empty() { UNNAMED.to_owned() } else { index.idxname.clone() };
        self.define(SqlObject::Index(QualifiedName { schema: table.schema.clone(), name }), Change::Create);
        for element in index.index_params.iter().chain(&index.index_including_params) {
            if let Some(NodeEnum::IndexElem(element)) = &element.node
                && !element.name.is_empty()
            {
                self.uses(SqlObject::Column { table: table.clone(), column: element.name.clone() });
            }
        }
        Ok(())
    }

    /// CREATE SEQUENCE (`change` create) or ALTER SEQUENCE (alter).
    fn sequence(&mut self, sequence: &Option<RangeVar>, options: &[Node], change: Change) -> Outcome {
        let what = if change == Change::Create { "CREATE SEQUENCE" } else { "ALTER SEQUENCE" };
        let relation = sequence.as_ref().ok_or_else(|| format!("{what} without a name"))?;
        self.define(SqlObject::Sequence(relation_name(relation)), change);
        self.sequence_options(options);
        Ok(())
    }

    // ----- any kind of object --------------------------------------------------

    fn comment(&mut self, comment: &protobuf::CommentStmt) -> Outcome {
        let object = comment.object.as_ref().and_then(|node| node.node.as_ref());
        let objects = objects_named(comment.objtype, object.into_iter().collect::<Vec<_>>().as_slice())
            .ok_or("COMMENT on this kind of object is not analysed")?;
        self.uses.extend(objects);
        Ok(())
    }

    // ----- schemas, extensions, types and functions --------------------------

    fn create_schema(&mut self, schema: &protobuf::CreateSchemaStmt) -> Outcome {
        self.define(SqlObject::Schema(schema.schemaname.clone()), Change::Create);
        if schema.schema_elts.is_empty() {
            Ok(())
        } else {
            Err("CREATE SCHEMA with schema elements is not analysed".to_owned())
        }
    }

    fn create_extension(&mut self, extension: &protobuf::CreateExtensionStmt) -> Outcome {
        self.define(SqlObject::Extension(extension.extname.clone()), Change::Create);
        for option in &extension.options {
            if let Some(NodeEnum::DefElem(option)) = &option.node
                && option.defname == "schema"
                && let Some(NodeEnum::String(schema)) = option.arg.as_ref().and_then(|arg| arg.node.as_ref())
            {
                self.uses(SqlObject::Schema(schema.sval.clone()));
            }
        }
        Ok(())
    }

    fn alter_enum(&mut self, alter: &protobuf::AlterEnumStmt) -> Outcome {
        self.define_type(&alter.type_name, Change::Alter)?;
        Err("ALTER TYPE changes enum values; statements that use a value only as a string literal are \
             not linked to it"
            .to_owned())
    }

    fn create_composite_type(&mut self, create: &protobuf::CompositeTypeStmt) -> Outcome {
        let relation = create.typevar.as_ref().ok_or("CREATE TYPE without a name")?;
        self.define(SqlObject::Type(relation_name(relation)), Change::Create);
        Ok(())
    }

    fn create_function(&mut self, function: &protobuf::CreateFunctionStmt) -> Outcome {
        let name = name_from_nodes(&function.funcname).ok_or("CREATE FUNCTION without a name")?;
        self.define(SqlObject::Function(name.clone()), Change::Create);
        match &function.sql_body {
            // A BEGIN ATOMIC body is parsed, and walked for references.
            Some(_) => Ok(()),
            None => Err(format!("the body of function {name} is not analysed")),
        }
    }

    // ----- data ----------------------------------------------------------------

    fn insert(&mut self, insert: &protobuf::InsertStmt) -> Outcome {
        let relation = insert.relation.as_ref().ok_or("INSERT without a table")?;
        let table = relation_name(relation);
        if insert.cols.is_empty() {
            self.uses(SqlObject::AllColumns(table.clone()));
        } else {
            self.use_columns(&table, result_target_names(&insert.cols));
        }
        if let Some(on_conflict) = &insert.on_conflict_clause {
            // ON CONFLICT needs a unique index or constraint, which may
            // come from any change to the table.
            self.uses(SqlObject::AllColumns(table.clone()));
            self.use_columns(&table, result_target_names(&on_conflict.target_list));
        }
        Ok(())
    }

    fn update(&mut self, update: &protobuf::UpdateStmt) -> Outcome {
        let relation = update.relation.as_ref().ok_or("UPDATE without a table")?;
        self.use_columns(&relation_name(relation), result_target_names(&update.target_list));
        Ok(())
    }

    fn copy(&mut self, copy: &protobuf::CopyStmt) {
        let Some(relation) = &copy.relation else { return };
        let table = relation_name(relation);
        let columns: Vec<String> = string_values(&copy.attlist).unwrap_or_default();
        if columns.is_empty() {
            self.uses(SqlObject::AllColumns(table));
        } else {
            self.use_columns(&table, columns);
        }
    }

    fn merge(&mut self, merge: &protobuf::MergeStmt) -> Outcome {
        // The actions name target columns outside column references;
        // count them all.
        let relation = merge.relation.as_ref().ok_or("MERGE without a target")?;
        self.uses(SqlObject::AllColumns(relation_name(relation)));
        Ok(())
    }

    /// `SELECT ... INTO` creates a table.
    fn select(&mut self, select: &protobuf::SelectStmt) {
        if let Some(relation) = select.into_clause.as_ref().and_then(|into| into.rel.as_ref()) {
            self.define(SqlObject::Table(relation_name(relation)), Change::Create);
        }
    }

    fn use_columns(&mut self, table: &QualifiedName, columns: Vec<String>) {
        for column in columns {
            self.uses(SqlObject::Column { table: table.clone(), column });
        }
    }

    fn create_table(&mut self, create: &protobuf::CreateStmt) -> Outcome {
        let relation = create.relation.as_ref().ok_or("CREATE TABLE without a name")?;
        let table = relation_name(relation);
        self.define(SqlObject::Table(table.clone()), Change::Create);
        for element in &create.table_elts {
            match &element.node {
                Some(NodeEnum::ColumnDef(column)) => self.column_definition(&table, column, Change::Create),
                Some(NodeEnum::Constraint(constraint)) => self.constraint(&table, constraint, Change::Create),
                Some(NodeEnum::TableLikeClause(like)) => {
                    if let Some(source) = &like.relation {
                        self.uses(SqlObject::AllColumns(relation_name(source)));
                    }
                }
                _ => {}
            }
        }
        for constraint in &create.constraints {
            if let Some(NodeEnum::Constraint(constraint)) = &constraint.node {
                self.constraint(&table, constraint, Change::Create);
            }
        }
        // Inherited and partition parents contribute their columns, now and
        // when columns are added to them later.
        for parent in &create.inh_relations {
            if let Some(NodeEnum::RangeVar(parent)) = &parent.node {
                let parent = relation_name(parent);
                self.uses(SqlObject::AllColumns(parent.clone()));
                self.define(SqlObject::Inherits { child: table.clone(), parent }, Change::Create);
            }
        }
        Ok(())
    }

    fn column_definition(&mut self, table: &QualifiedName, column: &ColumnDef, change: Change) {
        self.define(SqlObject::Column { table: table.clone(), column: column.colname.clone() }, change);
        let serial = column
            .type_name
            .as_ref()
            .and_then(|type_name| string_values(&type_name.names))
            .and_then(|names| names.last().cloned())
            .is_some_and(|name| SERIAL_TYPES.contains(&name.as_str()));
        let identity = !column.identity.is_empty()
            || column.constraints.iter().any(|constraint| {
                matches!(&constraint.node, Some(NodeEnum::Constraint(constraint)) if constraint.contype == ConstrType::ConstrIdentity as i32)
            });
        if serial || identity {
            // PostgreSQL creates and names a sequence for it.
            let sequence = QualifiedName { schema: table.schema.clone(), name: UNNAMED.to_owned() };
            self.define(SqlObject::Sequence(sequence), Change::Create);
        }
        for constraint in &column.constraints {
            if let Some(NodeEnum::Constraint(constraint)) = &constraint.node {
                self.constraint(table, constraint, Change::Create);
            }
        }
    }

    fn constraint(&mut self, table: &QualifiedName, constraint: &Constraint, change: Change) {
        let contype = ConstrType::try_from(constraint.contype).unwrap_or(ConstrType::Undefined);
        let is_named_object = matches!(
            contype,
            ConstrType::ConstrCheck
                | ConstrType::ConstrPrimary
                | ConstrType::ConstrUnique
                | ConstrType::ConstrExclusion
                | ConstrType::ConstrForeign
        );
        if is_named_object {
            // Without a name, PostgreSQL makes one up.
            let name = if constraint.conname.is_empty() { UNNAMED.to_owned() } else { constraint.conname.clone() };
            self.define(SqlObject::Constraint { table: table.clone(), name: name.clone() }, change);
            if matches!(contype, ConstrType::ConstrPrimary | ConstrType::ConstrUnique | ConstrType::ConstrExclusion)
                && constraint.indexname.is_empty()
            {
                // Backed by an index of the same name.
                self.define(SqlObject::Index(QualifiedName { schema: table.schema.clone(), name }), change);
            }
        }
        if !constraint.indexname.is_empty() {
            // UNIQUE / PRIMARY KEY USING INDEX turns an existing index into the constraint.
            let index = QualifiedName { schema: table.schema.clone(), name: constraint.indexname.clone() };
            self.define(SqlObject::Index(index), Change::Rename);
        }
        let excluded_columns = constraint.exclusions.iter().filter_map(|exclusion| match &exclusion.node {
            Some(NodeEnum::List(pair)) => match pair.items.first().and_then(|element| element.node.as_ref()) {
                Some(NodeEnum::IndexElem(element)) if !element.name.is_empty() => Some(element.name.clone()),
                _ => None,
            },
            _ => None,
        });
        for column in string_values(&constraint.keys)
            .unwrap_or_default()
            .into_iter()
            .chain(string_values(&constraint.fk_attrs).unwrap_or_default())
            .chain(string_values(&constraint.including).unwrap_or_default())
            .chain(excluded_columns)
        {
            self.uses(SqlObject::Column { table: table.clone(), column });
        }
        if contype == ConstrType::ConstrForeign
            && let Some(referenced) = &constraint.pktable
        {
            // The referenced columns need a unique index or constraint, which
            // may come from any change to the referenced table.
            let referenced = relation_name(referenced);
            for column in string_values(&constraint.pk_attrs).unwrap_or_default() {
                self.uses(SqlObject::Column { table: referenced.clone(), column });
            }
            self.uses(SqlObject::AllColumns(referenced));
        }
    }

    fn alter_table(&mut self, alter: &protobuf::AlterTableStmt) -> Outcome {
        let relation = alter.relation.as_ref().ok_or("ALTER TABLE without a name")?;
        let name = relation_name(relation);
        let object = relation_object(alter.objtype, name.clone())
            .ok_or_else(|| format!("ALTER of a {} is not analysed", object_kind(alter.objtype)))?;
        let target = AlterTarget { is_type: matches!(object, SqlObject::Type(_)), name };
        self.define(object, Change::Alter);
        let mut notes = Vec::new();
        for command in &alter.cmds {
            if let Some(NodeEnum::AlterTableCmd(command)) = &command.node {
                notes.extend(self.alter_table_command(&target, command));
            }
        }
        if target.is_type && !alter.cmds.is_empty() {
            notes.push(
                "changes to a composite type's attributes are not linked to the statements using them".to_owned(),
            );
        }
        if notes.is_empty() { Ok(()) } else { Err(notes.join("; ")) }
    }

    /// One command of an ALTER TABLE; returns why it is not fully analysed.
    fn alter_table_command(&mut self, target: &AlterTarget, command: &protobuf::AlterTableCmd) -> Option<String> {
        let name = &target.name;
        let subtype = AlterTableType::try_from(command.subtype).unwrap_or(AlterTableType::Undefined);
        let definition = command.def.as_ref().and_then(|def| def.node.as_ref());
        let column = |column: &str| SqlObject::Column { table: name.clone(), column: column.to_owned() };
        let constraint = || SqlObject::Constraint { table: name.clone(), name: command.name.clone() };
        match subtype {
            AlterTableType::AtAddColumn | AlterTableType::AtAddColumnToView => {
                if let Some(NodeEnum::ColumnDef(column)) = definition {
                    if target.is_type {
                        return None;
                    }
                    self.column_definition(name, column, Change::Create);
                }
            }
            AlterTableType::AtDropColumn => {
                if !target.is_type {
                    self.define(column(&command.name), Change::Drop);
                }
            }
            AlterTableType::AtColumnDefault
            | AlterTableType::AtCookedColumnDefault
            | AlterTableType::AtDropNotNull
            | AlterTableType::AtSetNotNull
            | AlterTableType::AtSetExpression
            | AlterTableType::AtDropExpression
            | AlterTableType::AtSetStatistics
            | AlterTableType::AtSetOptions
            | AlterTableType::AtResetOptions
            | AlterTableType::AtSetStorage
            | AlterTableType::AtSetCompression
            | AlterTableType::AtAlterColumnType
            | AlterTableType::AtAlterColumnGenericOptions
            | AlterTableType::AtAddIdentity
            | AlterTableType::AtSetIdentity
            | AlterTableType::AtDropIdentity
                if !command.name.is_empty() && !target.is_type =>
            {
                self.define(column(&command.name), Change::Alter);
            }
            AlterTableType::AtAddConstraint => {
                if let Some(NodeEnum::Constraint(added)) = definition {
                    self.constraint(name, added, Change::Create);
                }
            }
            AlterTableType::AtValidateConstraint if !command.name.is_empty() => {
                self.define(constraint(), Change::Alter);
            }
            AlterTableType::AtDropConstraint => self.define(constraint(), Change::Drop),
            AlterTableType::AtAddInherit | AlterTableType::AtDropInherit => {
                let change = if subtype == AlterTableType::AtAddInherit { Change::Create } else { Change::Drop };
                self.alter_inheritance(name, definition, change);
            }
            AlterTableType::AtAttachPartition
            | AlterTableType::AtDetachPartition
            | AlterTableType::AtDetachPartitionFinalize => {
                let change = if subtype == AlterTableType::AtAttachPartition { Change::Create } else { Change::Drop };
                self.alter_partition(name, definition, change);
            }
            // Anything else may involve any column, and its order relative
            // to other changes of the table may matter (OWNER TO, row
            // level security, ...); the generic walk finds other relations
            // it names.
            _ => self.uses(SqlObject::AllColumns(name.clone())),
        }
        (command.behavior == DropBehavior::DropCascade as i32).then(|| CASCADE.to_owned())
    }

    /// `ALTER TABLE child INHERIT parent` (`change` create) or `NO INHERIT` (drop).
    fn alter_inheritance(&mut self, child: &QualifiedName, parent: Option<&NodeEnum>, change: Change) {
        if let Some(NodeEnum::RangeVar(parent)) = parent {
            self.define(SqlObject::Inherits { child: child.clone(), parent: relation_name(parent) }, change);
        }
        self.uses(SqlObject::AllColumns(child.clone()));
    }

    /// `ALTER TABLE parent ATTACH PARTITION child` (`change` create) or `DETACH` (drop).
    fn alter_partition(&mut self, parent: &QualifiedName, partition: Option<&NodeEnum>, change: Change) {
        if let Some(NodeEnum::PartitionCmd(partition)) = partition
            && let Some(child) = &partition.name
        {
            self.define(SqlObject::Inherits { child: relation_name(child), parent: parent.clone() }, change);
        }
        self.uses(SqlObject::AllColumns(parent.clone()));
    }

    fn rename(&mut self, rename: &protobuf::RenameStmt) -> Outcome {
        let rename_type = rename.rename_type;
        let relation = rename.relation.as_ref().map(relation_name);
        let object = rename.object.as_ref().and_then(|node| node.node.as_ref());
        let new_name = rename.newname.clone();
        if rename_type == ObjectType::ObjectColumn as i32 || rename_type == ObjectType::ObjectTabconstraint as i32 {
            let table = relation.ok_or("RENAME without a table")?;
            let (old, new) = if rename_type == ObjectType::ObjectColumn as i32 {
                (
                    SqlObject::Column { table: table.clone(), column: rename.subname.clone() },
                    SqlObject::Column { table: table.clone(), column: new_name },
                )
            } else {
                (
                    SqlObject::Constraint { table: table.clone(), name: rename.subname.clone() },
                    SqlObject::Constraint { table: table.clone(), name: new_name },
                )
            };
            let table_object = relation_object(rename.relation_type, table.clone()).unwrap_or(SqlObject::Table(table));
            self.define(table_object, Change::Alter);
            self.define(old, Change::Rename);
            self.define(new, Change::Create);
            return Ok(());
        }
        if let Some(table) = relation
            && let Some(old) = relation_object(rename_type, table.clone())
            && let Some(new) =
                relation_object(rename_type, QualifiedName { schema: table.schema, name: new_name.clone() })
        {
            self.define(old, Change::Rename);
            self.define(new, Change::Create);
            return Ok(());
        }
        let old = objects_named(rename_type, object.into_iter().collect::<Vec<_>>().as_slice())
            .and_then(|objects| objects.into_iter().next())
            .or_else(|| {
                (rename_type == ObjectType::ObjectSchema as i32).then(|| SqlObject::Schema(rename.subname.clone()))
            })
            .ok_or_else(|| format!("RENAME of a {} is not analysed", object_kind(rename_type)))?;
        let new = match &old {
            SqlObject::Schema(_) => SqlObject::Schema(new_name),
            SqlObject::Type(name) => SqlObject::Type(QualifiedName { schema: name.schema.clone(), name: new_name }),
            SqlObject::Function(name) => {
                SqlObject::Function(QualifiedName { schema: name.schema.clone(), name: new_name })
            }
            _ => return Err(format!("RENAME of a {} is not analysed", object_kind(rename_type))),
        };
        self.define(old, Change::Rename);
        self.define(new, Change::Create);
        Ok(())
    }

    fn drop(&mut self, drop: &protobuf::DropStmt) -> Outcome {
        let objects: Vec<&NodeEnum> = drop.objects.iter().filter_map(|node| node.node.as_ref()).collect();
        let dropped = objects_named(drop.remove_type, &objects)
            .ok_or_else(|| format!("DROP of a {} is not analysed", object_kind(drop.remove_type)))?;
        for object in dropped {
            self.define(object, Change::Drop);
        }
        if drop.behavior == DropBehavior::DropCascade as i32 { Err(CASCADE.to_owned()) } else { Ok(()) }
    }

    /// GRANT and REVOKE alter an object's privileges, and their order
    /// matters (a REVOKE must stay after the GRANT it undoes). On a relation
    /// they also count as using all its columns, which orders them against
    /// every other change to it.
    fn grant(&mut self, grant: &protobuf::GrantStmt) -> Outcome {
        let objects: Vec<&NodeEnum> = grant.objects.iter().filter_map(|node| node.node.as_ref()).collect();
        for object in &objects {
            if let NodeEnum::RangeVar(relation) = object {
                let relation = relation_name(relation);
                self.uses(SqlObject::AllColumns(relation.clone()));
                self.define(SqlObject::Table(relation), Change::Alter);
            }
        }
        let others: Vec<&NodeEnum> =
            objects.iter().copied().filter(|object| !matches!(object, NodeEnum::RangeVar(_))).collect();
        if others.is_empty() {
            return Ok(());
        }
        let named = objects_named(grant.objtype, &others)
            .ok_or_else(|| format!("GRANT on a {} is not analysed", object_kind(grant.objtype)))?;
        for object in named {
            self.define(object, Change::Alter);
        }
        Ok(())
    }

    fn define_type(&mut self, names: &[Node], change: Change) -> Outcome {
        let name = name_from_nodes(names).ok_or("type without a name")?;
        self.define(SqlObject::Type(name), change);
        Ok(())
    }

    /// `OWNED BY table.column` ties a sequence to a column.
    fn sequence_options(&mut self, options: &[Node]) {
        for option in options {
            if let Some(NodeEnum::DefElem(option)) = &option.node
                && option.defname == "owned_by"
                && let Some(NodeEnum::List(list)) = option.arg.as_ref().and_then(|arg| arg.node.as_ref())
                && let Some(parts) = string_values(&list.items)
                && let Some((column, table_parts)) = parts.split_last()
                && let Some(table) = qualified_name_from_parts(table_parts)
            {
                self.uses(SqlObject::Column { table, column: column.clone() });
            }
        }
    }

    /// Uses found by the generic walk: relations, types, functions,
    /// columns (resolved against the statement's relations) and schemas.
    fn add_generic_uses(&mut self) {
        let relations: Vec<(QualifiedName, Option<String>)> =
            self.references.relations.iter().map(|relation| (relation.name.clone(), relation.alias.clone())).collect();
        for (relation, _) in &relations {
            self.uses.insert(SqlObject::Table(relation.clone()));
        }
        for relation in std::mem::take(&mut self.references.regclass_relations) {
            self.uses.insert(SqlObject::Table(relation));
        }
        for sequence in std::mem::take(&mut self.references.sequences) {
            self.uses.insert(SqlObject::Sequence(sequence));
        }
        for operator in std::mem::take(&mut self.references.operators) {
            if !is_system(&operator) {
                self.uses.insert(SqlObject::Operator(operator));
            }
        }
        for operator_class in std::mem::take(&mut self.references.operator_classes) {
            if !is_system(&operator_class) {
                self.uses.insert(SqlObject::OperatorClass(operator_class));
            }
        }
        for function in std::mem::take(&mut self.references.functions) {
            if !is_system(&function) {
                self.uses.insert(SqlObject::Function(function));
            }
        }
        for type_name in std::mem::take(&mut self.references.types) {
            if !is_system(&type_name) {
                self.uses.insert(SqlObject::Type(type_name));
            }
        }
        for parts in std::mem::take(&mut self.references.columns) {
            for object in resolve_column_reference(&parts, &relations) {
                self.uses.insert(object);
            }
        }
        let schemas: BTreeSet<String> = self
            .uses
            .iter()
            .chain(self.defines.iter().map(|definition| &definition.object))
            .filter_map(|object| object.schema().map(str::to_owned))
            .filter(|schema| !SYSTEM_SCHEMAS.contains(&schema.as_str()))
            .collect();
        for schema in schemas {
            if !self.defines.iter().any(|definition| definition.object == SqlObject::Schema(schema.clone())) {
                self.uses.insert(SqlObject::Schema(schema));
            }
        }
        self.forget_uses_of_created_relations();
    }

    /// The relation a statement creates appears in its parse tree like a
    /// relation it uses (`CREATE SEQUENCE s`, `CREATE TABLE t AS ...`, a
    /// view); it, and its columns, are not uses.
    fn forget_uses_of_created_relations(&mut self) {
        let created: Vec<QualifiedName> = self
            .defines
            .iter()
            .filter(|definition| definition.change == Change::Create && !definition.object.is_unnamed())
            .filter_map(|definition| definition.object.relation_name().cloned())
            .collect();
        // Exactly as written: `CREATE TABLE app.t AS SELECT * FROM t` may read
        // another table `t`, which stays a use.
        let is_created = |name: &QualifiedName| created.contains(name);
        self.uses.retain(|used| {
            let relation = used.relation_name().or_else(|| used.owning_table());
            !relation.is_some_and(is_created)
        });
    }
}

/// The columns a column reference may mean. An unqualified column may come
/// from any relation of the statement; a qualified one from the relation
/// with that alias or name (any relation when none matches, e.g. a field of
/// a composite column).
fn resolve_column_reference(parts: &[Option<String>], relations: &[(QualifiedName, Option<String>)]) -> Vec<SqlObject> {
    let column_of = |table: &QualifiedName, column: &Option<String>| match column {
        Some(column) => SqlObject::Column { table: table.clone(), column: column.clone() },
        None => SqlObject::AllColumns(table.clone()),
    };
    let all = |column: &Option<String>| relations.iter().map(|(table, _)| column_of(table, column)).collect();
    match parts {
        [column] => all(column),
        [Some(qualifier), column] => {
            let matching: Vec<SqlObject> = relations
                .iter()
                .filter(|(table, alias)| match alias {
                    Some(alias) => alias == qualifier,
                    None => &table.name == qualifier,
                })
                .map(|(table, _)| column_of(table, column))
                .collect();
            if matching.is_empty() { all(column) } else { matching }
        }
        [Some(schema), Some(table), column] => vec![column_of(&QualifiedName::qualified(schema, table), column)],
        [.., column] => all(column),
        [] => Vec::new(),
    }
}

fn is_system(name: &QualifiedName) -> bool {
    name.schema.as_deref().is_some_and(|schema| SYSTEM_SCHEMAS.contains(&schema))
}

fn relation_name(relation: &RangeVar) -> QualifiedName {
    QualifiedName {
        schema: (!relation.schemaname.is_empty()).then(|| relation.schemaname.clone()),
        name: relation.relname.clone(),
    }
}

/// The object for a relation of `object_type` (an `ObjectType`) named `name`.
fn relation_object(object_type: i32, name: QualifiedName) -> Option<SqlObject> {
    match ObjectType::try_from(object_type).ok()? {
        ObjectType::ObjectTable | ObjectType::ObjectForeignTable => Some(SqlObject::Table(name)),
        ObjectType::ObjectView | ObjectType::ObjectMatview => Some(SqlObject::View(name)),
        ObjectType::ObjectIndex => Some(SqlObject::Index(name)),
        ObjectType::ObjectSequence => Some(SqlObject::Sequence(name)),
        ObjectType::ObjectType => Some(SqlObject::Type(name)),
        _ => None,
    }
}

/// The objects named in a DROP or COMMENT of `object_type`, or `None` when
/// that kind of object is not analysed.
fn objects_named(object_type: i32, objects: &[&NodeEnum]) -> Option<Vec<SqlObject>> {
    let kind = ObjectType::try_from(object_type).ok()?;
    let mut result = Vec::new();
    for object in objects {
        let named = match (kind, object) {
            (ObjectType::ObjectSchema, NodeEnum::String(name)) => SqlObject::Schema(name.sval.clone()),
            (ObjectType::ObjectExtension, NodeEnum::String(name)) => SqlObject::Extension(name.sval.clone()),
            (ObjectType::ObjectType | ObjectType::ObjectDomain, NodeEnum::TypeName(type_name)) => {
                SqlObject::Type(name_from_nodes(&type_name.names)?)
            }
            (ObjectType::ObjectType | ObjectType::ObjectDomain, NodeEnum::List(list)) => {
                SqlObject::Type(name_from_nodes(&list.items)?)
            }
            (
                ObjectType::ObjectFunction | ObjectType::ObjectProcedure | ObjectType::ObjectRoutine,
                NodeEnum::ObjectWithArgs(function),
            ) => SqlObject::Function(name_from_nodes(&function.objname)?),
            (ObjectType::ObjectColumn, NodeEnum::List(list)) => {
                let parts = string_values(&list.items)?;
                let (column, table_parts) = parts.split_last()?;
                SqlObject::Column { table: qualified_name_from_parts(table_parts)?, column: column.clone() }
            }
            (_, NodeEnum::List(list)) => relation_object(object_type, name_from_nodes(&list.items)?)?,
            _ => return None,
        };
        result.push(named);
    }
    Some(result)
}

fn name_from_nodes(nodes: &[Node]) -> Option<QualifiedName> {
    qualified_name_from_parts(&string_values(nodes)?)
}

/// The text of every node, when all are `String` nodes.
fn string_values(nodes: &[Node]) -> Option<Vec<String>> {
    nodes
        .iter()
        .map(|node| match &node.node {
            Some(NodeEnum::String(text)) => Some(text.sval.clone()),
            _ => None,
        })
        .collect()
}

/// The column names of `INSERT (...)` or `UPDATE ... SET`.
fn result_target_names(targets: &[Node]) -> Vec<String> {
    targets
        .iter()
        .filter_map(|target| match &target.node {
            // `SET (a, b) = ...` also gives one named target per column.
            Some(NodeEnum::ResTarget(target)) if !target.name.is_empty() => Some(target.name.clone()),
            _ => None,
        })
        .collect()
}

fn object_kind(object_type: i32) -> String {
    match ObjectType::try_from(object_type) {
        Ok(kind) => {
            let name = kind.as_str_name();
            name.strip_prefix("OBJECT_").unwrap_or(name).to_lowercase().replace('_', " ")
        }
        Err(_) => "object".to_owned(),
    }
}

/// The node's type name without the `Stmt` suffix, e.g. `CreateTrig`.
fn statement_kind(statement: &NodeEnum) -> String {
    let debug = format!("{statement:?}");
    let name = debug.split(['(', ' ', '{']).next().unwrap_or("unknown");
    name.strip_suffix("Stmt").unwrap_or(name).to_owned()
}

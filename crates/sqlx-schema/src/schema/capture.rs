//! Reading a [`DatabaseSchema`] from the system catalog.
//!
//! Everything is read in one transaction with `search_path` set to
//! `pg_catalog` only, so the definitions PostgreSQL prints name every
//! user object with its schema (`public.person`): rendered SQL then means
//! the same whatever `search_path` it runs with, and a capture does not
//! depend on the connection's settings.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sqlx::{AssertSqlSafe, Connection, PgConnection};

use super::quote;
use super::{
    ColumnReference, CompositeAttribute, CompositeType, Constraint, ConstraintKind, DatabaseSchema, Domain,
    DomainConstraint, EnumType, Extension, Function, Generated, GeneratedKind, Identity, IdentityKind, NamedStatement,
    Partition, Policy, QualifiedName, ReplicaIdentity, RoutineKind, RowSecurity, SCHEMA_FILE_FORMAT_VERSION, Sequence,
    SequenceOptions, Table, TriggerFiring, UnsupportedObject, View,
};
use crate::state::{EVENT_LOG_TABLE, STATE_TABLE};

/// Schemas that belong to PostgreSQL itself (`n` is `pg_namespace`).
const USER_SCHEMA: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'";

/// `NOT EXISTS` an extension owning the object `oid` of `catalog`.
fn not_in_extension(catalog: &str, oid: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM pg_depend ext WHERE ext.classid = '{catalog}'::regclass AND ext.objid = {oid} AND ext.deptype = 'e')"
    )
}

/// Run a constant query (assembled from the constants above) and decode its rows.
async fn rows<T>(connection: &mut PgConnection, query: String) -> Result<Vec<T>, sqlx::Error>
where
    T: for<'row> sqlx::FromRow<'row, sqlx::postgres::PgRow> + Send + Unpin,
{
    sqlx::query_as(AssertSqlSafe(query)).fetch_all(&mut *connection).await
}

/// The framework's own tables (in `public` only: an application table of
/// the same name in another schema is like any other).
pub(super) fn is_bookkeeping(schema: &str, table: &str) -> bool {
    schema == "public" && (table == STATE_TABLE || table == EVENT_LOG_TABLE)
}

/// A column default or a constraint, whose needs are also kept apart from
/// its table's or domain's (to add it later when it closes a cycle).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Part {
    /// The key of its table or domain.
    owner: String,
    kind: PartKind,
    /// The column's or constraint's name.
    name: String,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PartKind {
    ColumnDefault,
    Constraint,
}

/// What a catalog row's oid stands for while reading dependencies: the
/// key of the object it belongs to.
#[derive(Default)]
struct ObjectKeys {
    /// `(catalog, oid)` -> object key.
    keys: HashMap<(&'static str, i64), String>,
    /// `(catalog, oid)` of column defaults and constraints -> what they are.
    parts: HashMap<(&'static str, i64), Part>,
}

impl ObjectKeys {
    fn insert(&mut self, catalog: &'static str, oid: i64, key: &str) {
        self.keys.insert((catalog, oid), key.to_owned());
    }

    fn insert_part(&mut self, catalog: &'static str, oid: i64, part: Part) {
        self.parts.insert((catalog, oid), part);
    }

    fn get(&self, catalog: &str, oid: i64) -> Option<&String> {
        self.keys.get(&(known_catalog(catalog)?, oid))
    }

    fn get_part(&self, catalog: &str, oid: i64) -> Option<&Part> {
        self.parts.get(&(known_catalog(catalog)?, oid))
    }
}

/// The catalogs are few and fixed; match them to the stored names.
fn known_catalog(catalog: &str) -> Option<&'static str> {
    Some(match catalog {
        "pg_class" => "pg_class",
        "pg_type" => "pg_type",
        "pg_proc" => "pg_proc",
        "pg_rewrite" => "pg_rewrite",
        "pg_attrdef" => "pg_attrdef",
        "pg_constraint" => "pg_constraint",
        _ => return None,
    })
}

type SequenceRow =
    (i64, String, String, String, i64, i64, i64, i64, i64, bool, Option<String>, Option<String>, Option<String>);
type TableRow = (
    i64,
    i64,
    String,
    String,
    String,
    String,
    bool,
    Option<String>,
    Option<String>,
    Vec<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);
type ColumnRow = (
    String,
    String,
    String,
    String,
    bool,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<bool>,
    Option<String>,
);
type PolicyRow = (String, String, String, bool, String, Vec<String>, Option<String>, Option<String>);
type ViewRow = (i64, i64, Option<i64>, String, String, String, String, bool, Vec<String>, String, Option<String>);

/// Collation of a column, attribute or domain when it differs from its
/// type's, as SQL (qualified unless it is a built-in one); `co` is
/// `pg_collation`, `con` its schema.
const COLLATION_SQL: &str = "CASE WHEN con.nspname = 'pg_catalog' THEN quote_ident(co.collname::text) ELSE quote_ident(con.nspname::text) || '.' || quote_ident(co.collname::text) END";

impl DatabaseSchema {
    /// Read the schema of the database `connection` is connected to,
    /// leaving out the framework's state tables and objects that belong
    /// to extensions. Reads only; changes nothing.
    pub async fn capture(connection: &mut PgConnection) -> Result<Self, sqlx::Error> {
        // One snapshot for the catalog queries (inside a transaction the
        // caller's snapshot rules).
        let mut transaction = if connection.is_in_transaction() {
            connection.begin().await?
        } else {
            connection.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?
        };
        // Rolled back below, which also restores the search path.
        sqlx::raw_sql("SET LOCAL search_path TO pg_catalog").execute(&mut *transaction).await?;
        let result = Capture::default().run(&mut transaction).await;
        transaction.rollback().await?;
        result
    }
}

#[derive(Default)]
struct Capture {
    schema: DatabaseSchema,
    keys: ObjectKeys,
    /// object key -> keys it needs.
    dependencies: BTreeMap<String, BTreeSet<String>>,
    /// relation key -> keys its indexes, triggers and policies need.
    part_dependencies: BTreeMap<String, BTreeSet<String>>,
    /// column default or constraint -> keys it needs.
    default_and_constraint_dependencies: BTreeMap<Part, BTreeSet<String>>,
    /// domain key -> keys its default needs.
    domain_default_dependencies: BTreeMap<String, BTreeSet<String>>,
    /// table or domain key -> keys it needs itself, not through a column
    /// default, a constraint or a domain's default.
    own_dependencies: BTreeMap<String, BTreeSet<String>>,
}

impl Capture {
    async fn run(mut self, connection: &mut PgConnection) -> Result<DatabaseSchema, sqlx::Error> {
        let version: i32 =
            sqlx::query_scalar("SELECT current_setting('server_version_num')::int").fetch_one(&mut *connection).await?;
        self.schema.format = SCHEMA_FILE_FORMAT_VERSION;
        self.schema.server_major_version = u32::try_from(version / 10_000).unwrap_or_default();
        self.schemas(connection).await?;
        self.extensions(connection).await?;
        self.enums(connection).await?;
        self.domains(connection).await?;
        self.composite_types(connection).await?;
        self.sequences(connection).await?;
        self.functions(connection).await?;
        self.tables(connection).await?;
        self.columns(connection).await?;
        self.constraints(connection).await?;
        self.views(connection).await?;
        self.indexes(connection).await?;
        self.triggers(connection).await?;
        self.row_security(connection).await?;
        self.policies(connection).await?;
        self.unsupported(connection).await?;
        self.dependencies(connection).await?;
        Ok(self.finish())
    }

    /// Sort everything into its stable order and attach the dependencies.
    fn finish(mut self) -> DatabaseSchema {
        let schema = &mut self.schema;
        let needs = |key: String| -> Vec<String> {
            self.dependencies.get(&key).map(|keys| keys.iter().cloned().collect()).unwrap_or_default()
        };
        let part_needs = |key: String| -> Vec<String> {
            self.part_dependencies.get(&key).map(|keys| keys.iter().cloned().collect()).unwrap_or_default()
        };
        let own_needs = |key: &str| -> Vec<String> {
            self.own_dependencies.get(key).map(|keys| keys.iter().cloned().collect()).unwrap_or_default()
        };
        let needs_by_name = |owner: &str, kind: PartKind| -> BTreeMap<String, Vec<String>> {
            self.default_and_constraint_dependencies
                .iter()
                .filter(|(part, _)| part.owner == owner && part.kind == kind)
                .map(|(part, keys)| (part.name.clone(), keys.iter().cloned().collect()))
                .collect()
        };
        for domain in &mut schema.domains {
            domain.depends_on = needs(format!("domain {}", domain.name));
            domain.constraints_depend_on = needs_by_name(&format!("domain {}", domain.name), PartKind::Constraint);
            domain.default_depends_on = self
                .domain_default_dependencies
                .get(&format!("domain {}", domain.name))
                .map(|keys| keys.iter().cloned().collect())
                .unwrap_or_default();
            domain.own_depends_on = own_needs(&format!("domain {}", domain.name));
            domain.constraints.sort_by(|left, right| left.name.cmp(&right.name));
        }
        for composite in &mut schema.composite_types {
            composite.depends_on = needs(format!("type {}", composite.name));
        }
        for function in &mut schema.functions {
            function.depends_on = needs(format!("function {}", function.signature()));
        }
        for table in &mut schema.tables {
            let mut depends_on = needs(format!("table {}", table.name));
            if let Some(partition) = &table.partition_of {
                let parent = format!("table {}", partition.parent);
                if !depends_on.contains(&parent) {
                    depends_on.push(parent);
                    depends_on.sort();
                }
            }
            table.depends_on = depends_on;
            let key = format!("table {}", table.name);
            let mut own_depends_on = own_needs(&key);
            if let Some(partition) = &table.partition_of {
                let parent = format!("table {}", partition.parent);
                if !own_depends_on.contains(&parent) {
                    own_depends_on.push(parent);
                    own_depends_on.sort();
                }
            }
            table.own_depends_on = own_depends_on;
            table.defaults_depend_on = needs_by_name(&key, PartKind::ColumnDefault);
            table.constraints_depend_on = needs_by_name(&key, PartKind::Constraint);
            table.parts_depend_on = part_needs(format!("table {}", table.name));
            table.constraints.sort_by(|left, right| left.name.cmp(&right.name));
            table.indexes.sort_by(|left, right| left.name.cmp(&right.name));
            table.triggers.sort_by(|left, right| left.name.cmp(&right.name));
            table.policies.sort_by(|left, right| left.name.cmp(&right.name));
        }
        for view in &mut schema.views {
            let kind = if view.materialized { "materialized view" } else { "view" };
            view.depends_on = needs(format!("{kind} {}", view.name));
            view.parts_depend_on = part_needs(format!("{kind} {}", view.name));
            view.indexes.sort_by(|left, right| left.name.cmp(&right.name));
            view.triggers.sort_by(|left, right| left.name.cmp(&right.name));
        }
        schema.schemas.sort();
        schema.extensions.sort_by(|left, right| left.name.cmp(&right.name));
        schema.enums.sort_by(|left, right| left.name.cmp(&right.name));
        schema.domains.sort_by(|left, right| left.name.cmp(&right.name));
        schema.composite_types.sort_by(|left, right| left.name.cmp(&right.name));
        schema.sequences.sort_by(|left, right| left.name.cmp(&right.name));
        schema.functions.sort_by_cached_key(Function::signature);
        schema.tables.sort_by(|left, right| left.name.cmp(&right.name));
        schema.views.sort_by(|left, right| left.name.cmp(&right.name));
        schema.unsupported.sort();
        schema.unsupported.dedup();
        self.schema
    }

    fn table_mut(&mut self, schema: &str, name: &str) -> Option<&mut Table> {
        self.schema.tables.iter_mut().find(|table| table.name.schema == schema && table.name.name == name)
    }

    fn view_mut(&mut self, schema: &str, name: &str) -> Option<&mut View> {
        self.schema.views.iter_mut().find(|view| view.name.schema == schema && view.name.name == name)
    }

    async fn schemas(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text FROM pg_namespace n WHERE {USER_SCHEMA} AND {}",
            not_in_extension("pg_namespace", "n.oid")
        );
        let names: Vec<(String,)> = rows(connection, query).await?;
        self.schema.schemas = names.into_iter().map(|(name,)| name).collect();
        Ok(())
    }

    async fn extensions(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let rows: Vec<(String, String, Vec<String>)> = rows(
            connection,
            "SELECT e.extname::text, n.nspname::text,
                    ARRAY(SELECT required.extname::text FROM pg_depend d
                          JOIN pg_extension required ON required.oid = d.refobjid
                          WHERE d.classid = 'pg_extension'::regclass AND d.objid = e.oid
                            AND d.refclassid = 'pg_extension'::regclass AND d.deptype = 'n'
                          ORDER BY 1)
             FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace"
                .to_owned(),
        )
        .await?;
        self.schema.extensions =
            rows.into_iter().map(|(name, schema, requires)| Extension { name, schema, requires }).collect();
        Ok(())
    }

    /// Arrays of a user type stand for the type in dependencies.
    async fn array_types(&mut self, connection: &mut PgConnection, element: i64, key: &str) -> Result<(), sqlx::Error> {
        let array: Option<i64> =
            sqlx::query_scalar("SELECT NULLIF(typarray, 0)::int8 FROM pg_type WHERE oid = $1::int8::oid")
                .bind(element)
                .fetch_one(&mut *connection)
                .await?;
        if let Some(array) = array {
            self.keys.insert("pg_type", array, key);
        }
        Ok(())
    }

    async fn enums(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT t.oid::int8, n.nspname::text, t.typname::text,
                    array_agg(e.enumlabel::text ORDER BY e.enumsortorder)
             FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace JOIN pg_enum e ON e.enumtypid = t.oid
             WHERE {USER_SCHEMA} AND {}
             GROUP BY t.oid, n.nspname, t.typname",
            not_in_extension("pg_type", "t.oid")
        );
        let rows: Vec<(i64, String, String, Vec<String>)> = rows(connection, query).await?;
        for (oid, schema, name, labels) in rows {
            let name = QualifiedName::new(schema, name);
            let key = format!("enum {name}");
            self.keys.insert("pg_type", oid, &key);
            self.array_types(connection, oid, &key).await?;
            self.schema.enums.push(EnumType { name, labels });
        }
        Ok(())
    }

    async fn domains(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        // The default from its expression tree (`typdefault` is text frozen
        // with the search path of its creation, names unqualified).
        let query = format!(
            "SELECT t.oid::int8, n.nspname::text, t.typname::text, format_type(t.typbasetype, t.typtypmod), t.typnotnull,
                    pg_get_expr(t.typdefaultbin, 0), CASE WHEN t.typcollation <> b.typcollation THEN {COLLATION_SQL} END
             FROM pg_type t
             JOIN pg_namespace n ON n.oid = t.typnamespace
             JOIN pg_type b ON b.oid = t.typbasetype
             LEFT JOIN pg_collation co ON co.oid = t.typcollation
             LEFT JOIN pg_namespace con ON con.oid = co.collnamespace
             WHERE t.typtype = 'd' AND {USER_SCHEMA} AND {}",
            not_in_extension("pg_type", "t.oid")
        );
        type DomainRow = (i64, String, String, String, bool, Option<String>, Option<String>);
        let domains: Vec<DomainRow> = rows(connection, query).await?;
        for (oid, schema, name, base_type, not_null, default, collation) in domains {
            let name = QualifiedName::new(schema, name);
            let key = format!("domain {name}");
            self.keys.insert("pg_type", oid, &key);
            self.array_types(connection, oid, &key).await?;
            self.schema.domains.push(Domain {
                name,
                base_type,
                not_null,
                default,
                collation,
                constraints: Vec::new(),
                depends_on: Vec::new(),
                constraints_depend_on: BTreeMap::new(),
                default_depends_on: Vec::new(),
                own_depends_on: Vec::new(),
            });
        }
        // Only CHECK constraints: NOT NULL is `typnotnull` (PostgreSQL 17
        // also lists it as a constraint).
        let query = format!(
            "SELECT con.oid::int8, n.nspname::text, t.typname::text, con.conname::text, pg_get_constraintdef(con.oid)
             FROM pg_constraint con
             JOIN pg_type t ON t.oid = con.contypid
             JOIN pg_namespace n ON n.oid = t.typnamespace
             WHERE con.contype = 'c' AND {USER_SCHEMA}"
        );
        let constraints: Vec<(i64, String, String, String, String)> = rows(connection, query).await?;
        for (oid, schema, domain_name, name, definition) in constraints {
            let Some(domain) = self
                .schema
                .domains
                .iter_mut()
                .find(|domain| domain.name.schema == schema && domain.name.name == domain_name)
            else {
                continue;
            };
            let key = format!("domain {}", domain.name);
            self.keys.insert_part(
                "pg_constraint",
                oid,
                Part { owner: key.clone(), kind: PartKind::Constraint, name: name.clone() },
            );
            domain.constraints.push(DomainConstraint { name, definition });
            self.keys.insert("pg_constraint", oid, &key);
        }
        Ok(())
    }

    async fn composite_types(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT t.oid::int8, c.oid::int8, n.nspname::text, t.typname::text
             FROM pg_type t
             JOIN pg_class c ON c.oid = t.typrelid
             JOIN pg_namespace n ON n.oid = t.typnamespace
             WHERE t.typtype = 'c' AND c.relkind = 'c' AND {USER_SCHEMA} AND {}",
            not_in_extension("pg_type", "t.oid")
        );
        let types: Vec<(i64, i64, String, String)> = rows(connection, query).await?;
        for (type_oid, class_oid, schema, name) in types {
            let name = QualifiedName::new(schema, name);
            let key = format!("type {name}");
            self.keys.insert("pg_type", type_oid, &key);
            self.keys.insert("pg_class", class_oid, &key);
            self.array_types(connection, type_oid, &key).await?;
            let attributes: Vec<(String, String, Option<String>)> = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod),
                        CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation THEN {COLLATION_SQL} END
                 FROM pg_attribute a
                 JOIN pg_type t ON t.oid = a.atttypid
                 LEFT JOIN pg_collation co ON co.oid = a.attcollation
                 LEFT JOIN pg_namespace con ON con.oid = co.collnamespace
                 WHERE a.attrelid = $1::int8::oid AND a.attnum > 0 AND NOT a.attisdropped
                 ORDER BY a.attnum"
            )))
            .bind(class_oid)
            .fetch_all(&mut *connection)
            .await?;
            self.schema.composite_types.push(CompositeType {
                name,
                attributes: attributes
                    .into_iter()
                    .map(|(name, data_type, collation)| CompositeAttribute { name, data_type, collation })
                    .collect(),
                depends_on: Vec::new(),
            });
        }
        Ok(())
    }

    async fn sequences(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT c.oid::int8, n.nspname::text, c.relname::text, format_type(s.seqtypid, NULL),
                    s.seqstart, s.seqincrement, s.seqmin, s.seqmax, s.seqcache, s.seqcycle,
                    owner.schema, owner.table_name, owner.column_name
             FROM pg_sequence s
             JOIN pg_class c ON c.oid = s.seqrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN LATERAL (
                 SELECT tn.nspname::text AS schema, t.relname::text AS table_name, a.attname::text AS column_name
                 FROM pg_depend d
                 JOIN pg_class t ON t.oid = d.refobjid
                 JOIN pg_namespace tn ON tn.oid = t.relnamespace
                 JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
                 WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                   AND d.refclassid = 'pg_class'::regclass AND d.deptype = 'a'
                 LIMIT 1
             ) owner ON true
             WHERE {USER_SCHEMA} AND {}
               AND NOT EXISTS (SELECT 1 FROM pg_depend i WHERE i.classid = 'pg_class'::regclass AND i.objid = c.oid AND i.deptype = 'i')",
            not_in_extension("pg_class", "c.oid")
        );
        let sequences: Vec<SequenceRow> = rows(connection, query).await?;
        for (
            oid,
            schema,
            name,
            data_type,
            start,
            increment,
            min_value,
            max_value,
            cache,
            cycle,
            owner_schema,
            owner_table,
            owner_column,
        ) in sequences
        {
            let name = QualifiedName::new(schema, name);
            self.keys.insert("pg_class", oid, &format!("sequence {name}"));
            let owned_by = match (owner_schema, owner_table, owner_column) {
                (Some(schema), Some(table), Some(column)) if !is_bookkeeping(&schema, &table) => {
                    Some(ColumnReference { table: QualifiedName::new(schema, table), column })
                }
                _ => None,
            };
            self.schema.sequences.push(Sequence {
                name,
                data_type,
                options: SequenceOptions { start, increment, min_value, max_value, cache, cycle },
                owned_by,
            });
        }
        Ok(())
    }

    async fn functions(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT p.oid::int8, n.nspname::text, p.proname::text, pg_get_function_identity_arguments(p.oid),
                    oidvectortypes(p.proargtypes), p.prokind::text, pg_get_functiondef(p.oid)
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE p.prokind IN ('f', 'p') AND {USER_SCHEMA} AND {}",
            not_in_extension("pg_proc", "p.oid")
        );
        let functions: Vec<(i64, String, String, String, String, String, String)> = rows(connection, query).await?;
        for (oid, schema, name, arguments, argument_types, kind, definition) in functions {
            let function = Function {
                name: QualifiedName::new(schema, name),
                arguments,
                argument_types,
                kind: if kind == "p" { RoutineKind::Procedure } else { RoutineKind::Function },
                definition,
                depends_on: Vec::new(),
            };
            self.keys.insert("pg_proc", oid, &format!("function {}", function.signature()));
            self.schema.functions.push(function);
        }
        Ok(())
    }

    async fn tables(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT c.oid::int8, c.reltype::int8, n.nspname::text, c.relname::text, c.relkind::text,
                    c.relpersistence::text, c.relispartition,
                    CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END,
                    pg_get_expr(c.relpartbound, c.oid),
                    coalesce(c.reloptions, '{{}}')::text[]
                        || ARRAY(SELECT 'toast.' || option FROM unnest(toast.reloptions) option),
                    parent_namespace.nspname::text, parent.relname::text, c.relreplident::text,
                    (SELECT i.relname::text FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid
                     WHERE x.indrelid = c.oid AND x.indisreplident)
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN pg_class toast ON toast.oid = c.reltoastrelid
             LEFT JOIN pg_inherits inherits ON inherits.inhrelid = c.oid AND inherits.inhseqno = 1
             LEFT JOIN pg_class parent ON parent.oid = inherits.inhparent
             LEFT JOIN pg_namespace parent_namespace ON parent_namespace.oid = parent.relnamespace
             WHERE c.relkind IN ('r', 'p') AND {USER_SCHEMA} AND {}",
            not_in_extension("pg_class", "c.oid")
        );
        let tables: Vec<TableRow> = rows(connection, query).await?;
        for (
            oid,
            row_type,
            schema,
            name,
            _kind,
            persistence,
            is_partition,
            partition_key,
            bound,
            options,
            parent_schema,
            parent_name,
            replica_identity,
            replica_index,
        ) in tables
        {
            if is_bookkeeping(&schema, &name) {
                continue;
            }
            let name = QualifiedName::new(schema, name);
            let replica_identity = self.replica_identity(&name, &replica_identity, replica_index);
            let key = format!("table {name}");
            self.keys.insert("pg_class", oid, &key);
            self.keys.insert("pg_type", row_type, &key);
            self.array_types(connection, row_type, &key).await?;
            let parent = parent_schema.zip(parent_name).map(|(schema, name)| QualifiedName::new(schema, name));
            let partition_of = match (is_partition, parent.clone(), bound) {
                (true, Some(parent), Some(bound)) => Some(Partition { parent, bound }),
                _ => None,
            };
            if !is_partition && parent.is_some() {
                self.schema.unsupported.push(UnsupportedObject {
                    kind: "table inheritance".to_owned(),
                    schema: Some(name.schema.clone()),
                    name: name.to_string(),
                });
            }
            self.schema.tables.push(Table {
                name,
                unlogged: persistence == "u",
                partition_key,
                partition_of,
                columns: Vec::new(),
                constraints: Vec::new(),
                indexes: Vec::new(),
                triggers: Vec::new(),
                replica_identity,
                row_security: None,
                policies: Vec::new(),
                options,
                depends_on: Vec::new(),
                defaults_depend_on: BTreeMap::new(),
                constraints_depend_on: BTreeMap::new(),
                own_depends_on: Vec::new(),
                parts_depend_on: Vec::new(),
            });
        }
        let query = "SELECT d.oid::int8, d.adrelid::int8, a.attname::text FROM pg_attrdef d
                     JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum"
            .to_owned();
        let defaults: Vec<(i64, i64, String)> = rows(connection, query).await?;
        for (default, table, column) in defaults {
            if let Some(key) = self.keys.get("pg_class", table).cloned() {
                self.keys.insert("pg_attrdef", default, &key);
                self.keys.insert_part(
                    "pg_attrdef",
                    default,
                    Part { owner: key, kind: PartKind::ColumnDefault, name: column },
                );
            }
        }
        Ok(())
    }

    /// Columns of tables; a partition's come from its parent (only the
    /// columns it defines itself are its own, and a partition defines none).
    async fn columns(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod),
                    a.attnotnull, pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text,
                    CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation THEN {COLLATION_SQL} END,
                    s.seqstart, s.seqincrement, s.seqmin, s.seqmax, s.seqcache, s.seqcycle,
                    format_type(s.seqtypid, NULL)
             FROM pg_attribute a
             JOIN pg_class c ON c.oid = a.attrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_type t ON t.oid = a.atttypid
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             LEFT JOIN pg_collation co ON co.oid = a.attcollation
             LEFT JOIN pg_namespace con ON con.oid = co.collnamespace
             LEFT JOIN LATERAL (
                 SELECT seq.* FROM pg_depend dep JOIN pg_sequence seq ON seq.seqrelid = dep.objid
                 WHERE dep.classid = 'pg_class'::regclass AND dep.refclassid = 'pg_class'::regclass
                   AND dep.refobjid = a.attrelid AND dep.refobjsubid = a.attnum AND dep.deptype = 'i'
                 LIMIT 1
             ) s ON true
             WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND a.attnum > 0 AND NOT a.attisdropped
               AND {USER_SCHEMA}
             ORDER BY n.nspname, c.relname, a.attnum"
        );
        let columns: Vec<ColumnRow> = rows(connection, query).await?;
        for row in columns {
            let (schema, table, name, data_type, not_null, default, identity, generated, collation) =
                (row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8);
            let sequence = match (row.9, row.10, row.11, row.12, row.13, row.14) {
                (Some(start), Some(increment), Some(min_value), Some(max_value), Some(cache), Some(cycle)) => {
                    Some(SequenceOptions { start, increment, min_value, max_value, cache, cycle })
                }
                _ => None,
            };
            let identity = match (identity.as_str(), sequence) {
                ("a", Some(options)) => Some(Identity { kind: IdentityKind::Always, options }),
                ("d", Some(options)) => Some(Identity { kind: IdentityKind::ByDefault, options }),
                _ => None,
            };
            let (default, generated) = match generated.as_str() {
                "s" => (None, default.map(|expression| Generated { expression, kind: GeneratedKind::Stored })),
                "v" => (None, default.map(|expression| Generated { expression, kind: GeneratedKind::Virtual })),
                _ => (default, None),
            };
            let Some(table) = self.table_mut(&schema, &table) else { continue };
            table.columns.push(super::Column { name, data_type, not_null, default, identity, generated, collation });
        }
        Ok(())
    }

    async fn constraints(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        // Inherited ones (a partition's copies of its parent's) come with
        // the parent's.
        let query = format!(
            "SELECT con.oid::int8, n.nspname::text, c.relname::text, con.conname::text, con.contype::text,
                    pg_get_constraintdef(con.oid)
             FROM pg_constraint con
             JOIN pg_class c ON c.oid = con.conrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE con.contype IN ('p', 'u', 'c', 'x', 'f') AND con.conparentid = 0 AND con.conislocal AND {USER_SCHEMA}"
        );
        let constraints: Vec<(i64, String, String, String, String, String)> = rows(connection, query).await?;
        for (oid, schema, table, name, kind, definition) in constraints {
            let kind = match kind.as_str() {
                "p" => ConstraintKind::PrimaryKey,
                "u" => ConstraintKind::Unique,
                "c" => ConstraintKind::Check,
                "x" => ConstraintKind::Exclusion,
                _ => ConstraintKind::ForeignKey,
            };
            if let Some(table) = self.table_mut(&schema, &table) {
                // What depends on it (a view grouping by a primary key)
                // records it as `constraint schema.table.name`.
                let key = format!("constraint {}.{}", table.name, quote::identifier(&name));
                let owner = format!("table {}", table.name);
                table.constraints.push(Constraint { name: name.clone(), kind, definition });
                self.keys.insert("pg_constraint", oid, &key);
                if matches!(kind, ConstraintKind::Check | ConstraintKind::Exclusion) {
                    self.keys.insert_part("pg_constraint", oid, Part { owner, kind: PartKind::Constraint, name });
                }
            }
        }
        Ok(())
    }

    /// A table's or materialized view's replica identity from
    /// `relreplident` and the index marked as it; one using an index that
    /// was dropped is listed as unsupported (no statement sets that).
    fn replica_identity(&mut self, name: &QualifiedName, code: &str, index: Option<String>) -> Option<ReplicaIdentity> {
        match (code, index) {
            ("f", _) => Some(ReplicaIdentity::Full),
            ("n", _) => Some(ReplicaIdentity::Nothing),
            ("i", Some(index)) => Some(ReplicaIdentity::Index { name: index }),
            ("i", None) => {
                self.schema.unsupported.push(UnsupportedObject {
                    kind: "replica identity".to_owned(),
                    schema: Some(name.schema.clone()),
                    name: name.to_string(),
                });
                None
            }
            _ => None,
        }
    }

    async fn views(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT c.oid::int8, c.reltype::int8,
                    (SELECT r.oid::int8 FROM pg_rewrite r WHERE r.ev_class = c.oid AND r.rulename = '_RETURN'),
                    n.nspname::text, c.relname::text, c.relkind::text, pg_get_viewdef(c.oid), c.relispopulated,
                    coalesce(c.reloptions, '{{}}')::text[]
                        || ARRAY(SELECT 'toast.' || option FROM unnest(toast.reloptions) option),
                    c.relreplident::text,
                    (SELECT i.relname::text FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid
                     WHERE x.indrelid = c.oid AND x.indisreplident)
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN pg_class toast ON toast.oid = c.reltoastrelid
             WHERE c.relkind IN ('v', 'm') AND {USER_SCHEMA} AND {}",
            not_in_extension("pg_class", "c.oid")
        );
        let views: Vec<ViewRow> = rows(connection, query).await?;
        for (
            oid,
            row_type,
            rule,
            schema,
            name,
            kind,
            definition,
            populated,
            options,
            replica_identity,
            replica_index,
        ) in views
        {
            let materialized = kind == "m";
            let name = QualifiedName::new(schema, name);
            // A plain view has none (its relreplident is not one to set).
            let replica_identity =
                if materialized { self.replica_identity(&name, &replica_identity, replica_index) } else { None };
            let key = format!("{} {name}", if materialized { "materialized view" } else { "view" });
            self.keys.insert("pg_class", oid, &key);
            self.keys.insert("pg_type", row_type, &key);
            if let Some(rule) = rule {
                self.keys.insert("pg_rewrite", rule, &key);
            }
            self.schema.views.push(View {
                name,
                materialized,
                definition,
                populated,
                options,
                indexes: Vec::new(),
                replica_identity,
                triggers: Vec::new(),
                depends_on: Vec::new(),
                parts_depend_on: Vec::new(),
            });
        }
        Ok(())
    }

    /// Indexes of tables and materialized views, except the ones that
    /// belong to a constraint and a partition's copies of its parent's.
    async fn indexes(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, i.relname::text, pg_get_indexdef(x.indexrelid)
             FROM pg_index x
             JOIN pg_class i ON i.oid = x.indexrelid
             JOIN pg_class c ON c.oid = x.indrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE {USER_SCHEMA}
               AND NOT EXISTS (SELECT 1 FROM pg_constraint con WHERE con.conindid = x.indexrelid AND con.contype IN ('p', 'u', 'x'))
               AND NOT EXISTS (SELECT 1 FROM pg_inherits h WHERE h.inhrelid = x.indexrelid)"
        );
        let indexes: Vec<(String, String, String, String)> = rows(connection, query).await?;
        for (schema, relation, name, definition) in indexes {
            let index = NamedStatement { name, definition, firing: None };
            if let Some(table) = self.table_mut(&schema, &relation) {
                table.indexes.push(index);
            } else if let Some(view) = self.view_mut(&schema, &relation) {
                view.indexes.push(index);
            }
        }
        Ok(())
    }

    async fn triggers(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, t.tgname::text, pg_get_triggerdef(t.oid), t.tgenabled::text
             FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE NOT t.tgisinternal AND t.tgparentid = 0 AND {USER_SCHEMA}"
        );
        let triggers: Vec<(String, String, String, String, String)> = rows(connection, query).await?;
        for (schema, relation, name, definition, enabled) in triggers {
            let firing = match enabled.as_str() {
                "D" => Some(TriggerFiring::Disabled),
                "R" => Some(TriggerFiring::Replica),
                "A" => Some(TriggerFiring::Always),
                _ => None,
            };
            let trigger = NamedStatement { name, definition, firing };
            if let Some(table) = self.table_mut(&schema, &relation) {
                table.triggers.push(trigger);
            } else if let Some(view) = self.view_mut(&schema, &relation) {
                view.triggers.push(trigger);
            }
        }
        Ok(())
    }

    async fn row_security(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, c.relrowsecurity, c.relforcerowsecurity FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE (c.relrowsecurity OR c.relforcerowsecurity) AND c.relkind IN ('r', 'p') AND {USER_SCHEMA}"
        );
        let tables: Vec<(String, String, bool, bool)> = rows(connection, query).await?;
        for (schema, table, enabled, forced) in tables {
            if let Some(table) = self.table_mut(&schema, &table) {
                table.row_security = Some(RowSecurity { enabled, forced });
            }
        }
        Ok(())
    }

    async fn policies(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, p.polname::text, p.polpermissive, p.polcmd::text,
                    CASE WHEN p.polroles = '{{0}}' THEN ARRAY['public']
                         ELSE ARRAY(SELECT r.rolname::text FROM pg_roles r WHERE r.oid = ANY (p.polroles) ORDER BY r.rolname) END,
                    pg_get_expr(p.polqual, p.polrelid), pg_get_expr(p.polwithcheck, p.polrelid)
             FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE {USER_SCHEMA}"
        );
        let policies: Vec<PolicyRow> = rows(connection, query).await?;
        for (schema, table, name, permissive, command, roles, using, with_check) in policies {
            let command = match command.as_str() {
                "r" => "SELECT",
                "a" => "INSERT",
                "w" => "UPDATE",
                "d" => "DELETE",
                _ => "ALL",
            }
            .to_owned();
            if let Some(table) = self.table_mut(&schema, &table) {
                table.policies.push(Policy { name, permissive, command, roles, using, with_check });
            }
        }
        Ok(())
    }

    /// Objects the model cannot describe, by kind and name.
    async fn unsupported(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let in_user_schema = |catalog: &str, alias: &str, namespace: &str, name: &str, kind: &str| {
            format!(
                "SELECT '{kind}', n.nspname::text, quote_ident(n.nspname) || '.' || {name} FROM {catalog} {alias}
                 JOIN pg_namespace n ON n.oid = {alias}.{namespace}
                 WHERE {USER_SCHEMA} AND {}",
                not_in_extension(catalog, &format!("{alias}.oid"))
            )
        };
        let queries = [
            format!(
                "SELECT 'rule', n.nspname::text, quote_ident(n.nspname) || '.' || quote_ident(c.relname) || '.' || quote_ident(r.rulename)
                 FROM pg_rewrite r
                 JOIN pg_class c ON c.oid = r.ev_class JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE r.rulename <> '_RETURN' AND {USER_SCHEMA}"
            ),
            in_user_schema("pg_statistic_ext", "s", "stxnamespace", "quote_ident(s.stxname)", "statistics"),
            in_user_schema("pg_collation", "co", "collnamespace", "quote_ident(co.collname)", "collation"),
            in_user_schema("pg_conversion", "cv", "connamespace", "quote_ident(cv.conname)", "conversion"),
            in_user_schema("pg_ts_config", "ts", "cfgnamespace", "quote_ident(ts.cfgname)", "text search configuration"),
            in_user_schema("pg_ts_dict", "ts", "dictnamespace", "quote_ident(ts.dictname)", "text search dictionary"),
            in_user_schema("pg_ts_parser", "ts", "prsnamespace", "quote_ident(ts.prsname)", "text search parser"),
            in_user_schema("pg_ts_template", "ts", "tmplnamespace", "quote_ident(ts.tmplname)", "text search template"),
            in_user_schema("pg_opclass", "oc", "opcnamespace", "quote_ident(oc.opcname)", "operator class"),
            in_user_schema("pg_opfamily", "of", "opfnamespace", "quote_ident(of.opfname)", "operator family"),
            in_user_schema(
                "pg_operator",
                "o",
                "oprnamespace",
                "o.oprname::text || '(' || format_type(o.oprleft, NULL) || ', ' || format_type(o.oprright, NULL) || ')'",
                "operator",
            ),
            format!(
                "SELECT CASE p.prokind WHEN 'a' THEN 'aggregate' ELSE 'window function' END, n.nspname::text,
                        quote_ident(n.nspname) || '.' || quote_ident(p.proname) || '(' || pg_get_function_identity_arguments(p.oid) || ')'
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                 WHERE p.prokind IN ('a', 'w') AND {USER_SCHEMA} AND {}",
                not_in_extension("pg_proc", "p.oid")
            ),
            format!(
                "SELECT CASE t.typtype WHEN 'r' THEN 'range type' ELSE 'base type' END, n.nspname::text,
                        quote_ident(n.nspname) || '.' || quote_ident(t.typname)
                 FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
                 WHERE (t.typtype = 'r' OR (t.typtype = 'b' AND NOT EXISTS (SELECT 1 FROM pg_type e WHERE e.typarray = t.oid)))
                   AND {USER_SCHEMA} AND {}",
                not_in_extension("pg_type", "t.oid")
            ),
            format!(
                "SELECT 'foreign table', n.nspname::text, quote_ident(n.nspname) || '.' || quote_ident(c.relname) FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relkind = 'f' AND {USER_SCHEMA} AND {}",
                not_in_extension("pg_class", "c.oid")
            ),
            format!(
                "SELECT 'event trigger', NULL::text, quote_ident(e.evtname) FROM pg_event_trigger e WHERE {}",
                not_in_extension("pg_event_trigger", "e.oid")
            ),
            format!(
                "SELECT 'foreign data wrapper', NULL::text, quote_ident(w.fdwname) FROM pg_foreign_data_wrapper w WHERE {}",
                not_in_extension("pg_foreign_data_wrapper", "w.oid")
            ),
            format!(
                "SELECT 'server', NULL::text, quote_ident(s.srvname) FROM pg_foreign_server s WHERE {}",
                not_in_extension("pg_foreign_server", "s.oid")
            ),
            "SELECT 'publication', NULL::text, quote_ident(p.pubname) FROM pg_publication p".to_owned(),
            format!(
                "SELECT 'cast', NULL::text, '(' || format_type(c.castsource, NULL) || ' AS ' || format_type(c.casttarget, NULL) || ')'
                 FROM pg_cast c WHERE c.oid >= 16384 AND {}",
                not_in_extension("pg_cast", "c.oid")
            ),
            // Tables made `OF` a composite type, or with an access method
            // other than heap.
            format!(
                "SELECT CASE WHEN c.reloftype <> 0 THEN 'typed table' ELSE 'table access method' END, n.nspname::text,
                        quote_ident(n.nspname) || '.' || quote_ident(c.relname)
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 LEFT JOIN pg_am am ON am.oid = c.relam
                 WHERE c.relkind IN ('r', 'p', 'm') AND (c.reloftype <> 0 OR am.amname NOT IN ('heap'))
                   AND {USER_SCHEMA} AND {}",
                not_in_extension("pg_class", "c.oid")
            ),
            // Unlogged sequences (PostgreSQL 15+) of their own (those of
            // unlogged tables follow their table).
            format!(
                "SELECT 'unlogged sequence', n.nspname::text, quote_ident(n.nspname) || '.' || quote_ident(c.relname)
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relkind = 'S' AND c.relpersistence = 'u' AND {USER_SCHEMA} AND {}
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
                                   AND d.objid = c.oid AND d.deptype IN ('a', 'i'))",
                not_in_extension("pg_class", "c.oid")
            ),
            // A partition's own column default or NOT NULL (it is created
            // from its parent's columns).
            format!(
                "SELECT 'partition column setting', n.nspname::text,
                        quote_ident(n.nspname) || '.' || quote_ident(c.relname) || '.' || quote_ident(a.attname)
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 JOIN pg_inherits i ON i.inhrelid = c.oid
                 JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                 JOIN pg_attribute pa ON pa.attrelid = i.inhparent AND pa.attname = a.attname
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                 LEFT JOIN pg_attrdef pd ON pd.adrelid = pa.attrelid AND pd.adnum = pa.attnum
                 WHERE c.relispartition AND {USER_SCHEMA}
                   AND (a.attnotnull <> pa.attnotnull
                        OR pg_get_expr(d.adbin, d.adrelid) IS DISTINCT FROM pg_get_expr(pd.adbin, pd.adrelid))"
            ),
            // A partition's copy of its parent's trigger that fires
            // otherwise (changed on the partition alone, for one).
            format!(
                "SELECT 'partition trigger setting', n.nspname::text,
                        quote_ident(n.nspname) || '.' || quote_ident(c.relname) || '.' || quote_ident(t.tgname)
                 FROM pg_trigger t
                 JOIN pg_trigger parent ON parent.oid = t.tgparentid
                 JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE t.tgenabled <> parent.tgenabled AND {USER_SCHEMA}"
            ),
            // An index an interrupted or failed CREATE INDEX CONCURRENTLY,
            // REINDEX CONCURRENTLY or DROP INDEX CONCURRENTLY left invalid
            // (its definition alone looks like a built index), also on a
            // table's TOAST table (counted in the table's schema).
            format!(
                "SELECT 'invalid index', coalesce(owner_namespace.nspname, n.nspname)::text,
                        quote_ident(n.nspname) || '.' || quote_ident(i.relname)
                 FROM pg_index x
                 JOIN pg_class i ON i.oid = x.indexrelid
                 JOIN pg_namespace n ON n.oid = i.relnamespace
                 LEFT JOIN pg_class owner ON n.nspname = 'pg_toast' AND owner.reltoastrelid = x.indrelid
                 LEFT JOIN pg_namespace owner_namespace ON owner_namespace.oid = owner.relnamespace
                 WHERE NOT x.indisvalid
                   AND ({USER_SCHEMA}
                        OR owner_namespace.nspname NOT IN ('pg_catalog', 'information_schema')
                           AND owner_namespace.nspname NOT LIKE 'pg_temp%')"
            ),
            // A partition an interrupted DETACH PARTITION ... CONCURRENTLY
            // left pending (PostgreSQL 14+; read through jsonb, as 13 has no
            // such column).
            format!(
                "SELECT 'pending partition detach', n.nspname::text, quote_ident(n.nspname) || '.' || quote_ident(c.relname)
                 FROM pg_inherits h
                 JOIN pg_class c ON c.oid = h.inhrelid
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE (to_jsonb(h) ->> 'inhdetachpending')::boolean AND {USER_SCHEMA}"
            ),
            // PostgreSQL 18 keeps NOT NULL as constraints; NOT VALID and
            // NO INHERIT are not kept. (Their names are not either: a
            // rename keeps the old one, and nothing but DROP CONSTRAINT
            // uses it.)
            format!(
                "SELECT 'not-null constraint', n.nspname::text,
                        quote_ident(n.nspname) || '.' || quote_ident(c.relname) || '.' || quote_ident(con.conname)
                 FROM pg_constraint con
                 JOIN pg_class c ON c.oid = con.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE con.contype = 'n' AND con.conislocal AND {USER_SCHEMA}
                   AND (NOT con.convalidated OR con.connoinherit)"
            ),
        ];
        for query in queries {
            let objects: Vec<(String, Option<String>, String)> = rows(connection, query).await?;
            self.schema.unsupported.extend(objects.into_iter().map(|(kind, schema, name)| UnsupportedObject {
                kind,
                schema,
                name,
            }));
        }
        Ok(())
    }

    /// What each type, sequence, function, table and view needs, from
    /// `pg_depend`'s normal dependencies.
    async fn dependencies(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        // What a table's (or materialized view's) checks and exclusion
        // constraints need counts as the relation's own (they are created
        // with it); what its indexes, triggers and policies need is kept
        // apart (`parts`): they are created after every relation, and a
        // function they use (which may itself need the table) cannot change
        // under them.
        // Before PostgreSQL 15 a generated column's expression records what
        // it needs on the column (`pg_class` with the column's number,
        // automatic) rather than on its `pg_attrdef` row: read as the latter.
        let query =
            "SELECT classid::regclass::text, objid::int8, refclassid::regclass::text, refobjid::int8, false, false
                     FROM pg_depend WHERE deptype = 'n'
                     UNION ALL
                     SELECT 'pg_attrdef', ad.oid::int8, d.refclassid::regclass::text, d.refobjid::int8, false, false
                     FROM pg_depend d
                     JOIN pg_attrdef ad ON ad.adrelid = d.objid AND ad.adnum = d.objsubid
                     WHERE d.classid = 'pg_class'::regclass AND d.objsubid <> 0 AND d.deptype = 'a'
                     UNION ALL
                     SELECT 'pg_class', part.relation::int8, d.refclassid::regclass::text, d.refobjid::int8,
                            part.created_later, true
                     FROM pg_depend d
                     JOIN LATERAL (
                         SELECT con.conrelid AS relation, false AS created_later FROM pg_constraint con
                          WHERE d.classid = 'pg_constraint'::regclass AND con.oid = d.objid
                            AND con.contype IN ('c', 'x') AND con.conrelid <> 0
                         UNION ALL
                         SELECT t.tgrelid, true FROM pg_trigger t
                          WHERE d.classid = 'pg_trigger'::regclass AND t.oid = d.objid
                         UNION ALL
                         SELECT p.polrelid, true FROM pg_policy p
                          WHERE d.classid = 'pg_policy'::regclass AND p.oid = d.objid
                         UNION ALL
                         SELECT x.indrelid, true FROM pg_index x
                          WHERE d.classid = 'pg_class'::regclass AND x.indexrelid = d.objid
                     ) part ON true
                     WHERE d.deptype = 'n'"
                .to_owned();
        let edges: Vec<(String, i64, String, i64, bool, bool)> = rows(connection, query).await?;
        for (catalog, oid, referenced_catalog, referenced_oid, created_later, rewritten) in edges {
            let Some(referenced) = self.keys.get(&referenced_catalog, referenced_oid) else { continue };
            // A column default's or constraint's own needs (from the edge
            // naming it, not the one rewritten to its relation).
            if let Some(part) = self.keys.get_part(&catalog, oid)
                && !created_later
                && &part.owner != referenced
            {
                self.default_and_constraint_dependencies.entry(part.clone()).or_default().insert(referenced.clone());
            }
            let Some(object) = self.keys.get(&catalog, oid) else { continue };
            if object != referenced {
                let map = if created_later { &mut self.part_dependencies } else { &mut self.dependencies };
                map.entry(object.clone()).or_default().insert(referenced.clone());
                // A table's own needs: its column types, its partition key.
                if catalog == "pg_class" && !rewritten && self.keys.get_part(&catalog, oid).is_none() {
                    self.own_dependencies.entry(object.clone()).or_default().insert(referenced.clone());
                }
            }
        }
        // A domain's default records what it needs as the domain's own
        // (`pg_type` rows, like its base type and collation): those other
        // than the base type and collation are the default's.
        let query = "SELECT d.objid::int8, d.refclassid::regclass::text, d.refobjid::int8,
                            (d.refclassid = 'pg_type'::regclass AND d.refobjid = t.typbasetype)
                            OR (d.refclassid = 'pg_collation'::regclass AND d.refobjid = t.typcollation)
                     FROM pg_depend d JOIN pg_type t ON t.oid = d.objid
                     WHERE d.classid = 'pg_type'::regclass AND d.deptype = 'n' AND t.typtype = 'd'"
            .to_owned();
        let edges: Vec<(i64, String, i64, bool)> = rows(connection, query).await?;
        for (oid, referenced_catalog, referenced_oid, of_domain_itself) in edges {
            let (Some(domain), Some(referenced)) =
                (self.keys.get("pg_type", oid), self.keys.get(&referenced_catalog, referenced_oid))
            else {
                continue;
            };
            if domain != referenced {
                let map =
                    if of_domain_itself { &mut self.own_dependencies } else { &mut self.domain_default_dependencies };
                map.entry(domain.clone()).or_default().insert(referenced.clone());
            }
        }
        Ok(())
    }
}

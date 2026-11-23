//! `Blueprint`: lo que recibe el closure de `create_collection` / `alter_collection`.

use mongodb::bson::Bson;
use serde::{Deserialize, Serialize};

use super::field::{Field, FieldDef, FieldKind, Item, kind};
use super::index::{IndexBuilder, IndexKind, IndexSpec, SpecialIndexBuilder, UniqueType};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameField {
    pub from: String,
    pub to: String,
    /// true = también hace `$rename` en los documentos.
    pub data: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropField {
    pub name: String,
    /// true = también hace `$unset` en los documentos.
    pub data: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum DropIndex {
    Name(String),
    On(String),
}

/// Definición de campos e índices de una colección.
///
/// ```ignore
/// Schema::create_collection(|col| {
///     col.id();
///     col.string("email").unique(UniqueType::Normal);
///     col.index("status,-created_at");
/// })
/// ```
#[derive(Debug, Default)]
pub struct Blueprint {
    pub(crate) fields: Vec<FieldDef>,
    pub(crate) indexes: Vec<IndexSpec>,
    pub(crate) renames: Vec<RenameField>,
    pub(crate) drops: Vec<DropField>,
    pub(crate) drop_indexes: Vec<DropIndex>,
    pub(crate) errors: Vec<String>,
}

impl Blueprint {
    pub(crate) fn build(f: impl FnOnce(&mut Blueprint)) -> Self {
        let mut bp = Blueprint::default();
        f(&mut bp);
        bp
    }

    fn push(&mut self, def: FieldDef) -> &mut FieldDef {
        self.fields.push(def);
        self.fields.last_mut().expect("campo recién agregado")
    }

    fn field<K>(&mut self, name: impl Into<String>, kind: FieldKind) -> Field<'_, K> {
        Field::new(self.push(FieldDef::new(name, kind)))
    }

    fn spec(&mut self, spec: IndexSpec) -> &mut IndexSpec {
        self.indexes.push(spec);
        self.indexes.last_mut().expect("índice recién agregado")
    }

    /// Integra un sub-Blueprint (object / array_of): sus índices quedan con la
    /// ruta completa (`profile.city`).
    fn absorb(&mut self, prefix: &str, sub: Blueprint) -> Vec<FieldDef> {
        for mut spec in sub.indexes {
            spec.fields = prefix_fields(prefix, &spec.fields);
            self.indexes.push(spec);
        }
        self.errors
            .extend(sub.errors.into_iter().map(|e| format!("{prefix}: {e}")));
        if !sub.renames.is_empty() || !sub.drops.is_empty() || !sub.drop_indexes.is_empty() {
            self.errors.push(format!(
                "{prefix}: rename_field, drop_field y drop_index se usan a nivel de colección (con la ruta completa)"
            ));
        }
        sub.fields
    }

    // === Tipos de campo =========================================

    /// `_id` (ObjectId).
    pub fn id(&mut self) -> Field<'_, kind::ObjectId> {
        self.field("_id", FieldKind::ObjectId)
    }

    /// String, `maxLength` 255 por defecto (`.len(n)` para cambiarlo).
    pub fn string(&mut self, name: impl Into<String>) -> Field<'_, kind::Str> {
        self.field(name, FieldKind::String)
    }

    /// String de longitud fija (`.len(n)`, por defecto 255).
    pub fn char(&mut self, name: impl Into<String>) -> Field<'_, kind::Char> {
        self.field(name, FieldKind::Char)
    }

    /// String sin límite de longitud.
    pub fn text(&mut self, name: impl Into<String>) -> Field<'_, kind::Text> {
        self.field(name, FieldKind::Text)
    }

    /// Entero. `.len(8|16|32|64)`, por defecto 32.
    pub fn int(&mut self, name: impl Into<String>) -> Field<'_, kind::Int> {
        self.field(name, FieldKind::Int)
    }

    /// Alias de `double`.
    pub fn float(&mut self, name: impl Into<String>) -> Field<'_, kind::Double> {
        self.field(name, FieldKind::Double)
    }

    pub fn double(&mut self, name: impl Into<String>) -> Field<'_, kind::Double> {
        self.field(name, FieldKind::Double)
    }

    /// Decimal128. `.len(precision, scale)`.
    pub fn decimal(&mut self, name: impl Into<String>) -> Field<'_, kind::Decimal> {
        self.field(name, FieldKind::Decimal)
    }

    pub fn boolean(&mut self, name: impl Into<String>) -> Field<'_, kind::Bool> {
        self.field(name, FieldKind::Boolean)
    }

    /// Fecha (se guarda como `date` a medianoche).
    pub fn date(&mut self, name: impl Into<String>) -> Field<'_, kind::Date> {
        self.field(name, FieldKind::Date)
    }

    pub fn date_time(&mut self, name: impl Into<String>) -> Field<'_, kind::Date> {
        self.field(name, FieldKind::DateTime)
    }

    /// Alias de `date_time` (no es el `Timestamp` interno de BSON).
    pub fn timestamp(&mut self, name: impl Into<String>) -> Field<'_, kind::Date> {
        self.field(name, FieldKind::DateTime)
    }

    /// `binData` subtipo 4.
    pub fn uuid(&mut self, name: impl Into<String>) -> Field<'_, kind::Uuid> {
        self.field(name, FieldKind::Uuid)
    }

    pub fn binary(&mut self, name: impl Into<String>) -> Field<'_, kind::Binary> {
        self.field(name, FieldKind::Binary)
    }

    /// Objeto sin esquema interno.
    pub fn json(&mut self, name: impl Into<String>) -> Field<'_, kind::Json> {
        self.field(name, FieldKind::Json)
    }

    /// Objeto con sus propios campos.
    pub fn object(&mut self, name: impl Into<String>, f: impl FnOnce(&mut Blueprint)) -> Field<'_, kind::Object> {
        let name = name.into();
        let sub = Blueprint::build(f);
        let fields = self.absorb(&name, sub);
        let def = FieldDef {
            fields,
            ..FieldDef::new(name, FieldKind::Object)
        };
        Field::new(self.push(def))
    }

    /// Array de un tipo simple.
    pub fn array(&mut self, name: impl Into<String>, item: Item) -> Field<'_, kind::Array> {
        let def = FieldDef {
            items: Some(Box::new(item.def())),
            ..FieldDef::new(name, FieldKind::Array)
        };
        Field::new(self.push(def))
    }

    /// Array de objetos con sus propios campos.
    pub fn array_of(&mut self, name: impl Into<String>, f: impl FnOnce(&mut Blueprint)) -> Field<'_, kind::Array> {
        let name = name.into();
        let sub = Blueprint::build(f);
        let fields = self.absorb(&name, sub);
        let item = FieldDef {
            fields,
            ..FieldDef::new("", FieldKind::Object)
        };
        let def = FieldDef {
            items: Some(Box::new(item)),
            ..FieldDef::new(name, FieldKind::Array)
        };
        Field::new(self.push(def))
    }

    /// Punto GeoJSON (`{ type: "Point", coordinates: [lng, lat] }`).
    pub fn point(&mut self, name: impl Into<String>) -> Field<'_, kind::Point> {
        self.field(name, FieldKind::Point)
    }

    /// String con valores permitidos.
    pub fn enum_(&mut self, name: impl Into<String>, values: &[&str]) -> Field<'_, kind::Enum> {
        let def = FieldDef {
            one_of: Some(values.iter().map(|v| Bson::String(v.to_string())).collect()),
            ..FieldDef::new(name, FieldKind::Enum)
        };
        Field::new(self.push(def))
    }

    /// ObjectId de referencia. Sin índice: agregar `.index()` si se necesita.
    pub fn foreign_id(&mut self, name: impl Into<String>) -> Field<'_, kind::ObjectId> {
        self.field(name, FieldKind::ObjectId)
    }

    /// `{name}_id` (ObjectId) + `{name}_type` (string) + índice compuesto.
    pub fn morphs(&mut self, name: impl Into<String>) {
        let name = name.into();
        self.push(FieldDef::new(format!("{name}_id"), FieldKind::ObjectId));
        self.push(FieldDef::new(format!("{name}_type"), FieldKind::String));
        self.spec(IndexSpec::new(IndexKind::Asc, format!("{name}_type,{name}_id")));
    }

    /// `created_at` + `updated_at` (date_time, nullable).
    pub fn timestamps(&mut self) {
        self.date_time("created_at").nullable();
        self.date_time("updated_at").nullable();
    }

    /// `deleted_at` (date_time, nullable + optional) con índice.
    pub fn soft_deletes(&mut self) {
        self.date_time("deleted_at").nullable().optional().index();
    }

    // === Índices sobre campos existentes ========================
    // Coma = compuesto, `-` = descendente, punto = anidado.

    pub fn index(&mut self, fields: impl Into<String>) -> IndexBuilder<'_> {
        IndexBuilder {
            spec: self.spec(IndexSpec::new(IndexKind::Asc, fields)),
        }
    }

    pub fn unique(&mut self, fields: impl Into<String>, unique: UniqueType) -> IndexBuilder<'_> {
        let mut spec = IndexSpec::new(IndexKind::Asc, fields);
        spec.unique = Some(unique);
        IndexBuilder { spec: self.spec(spec) }
    }

    /// Índice de texto. Mongo permite uno solo por colección.
    pub fn full_text(&mut self, fields: impl Into<String>) -> SpecialIndexBuilder<'_> {
        SpecialIndexBuilder {
            spec: self.spec(IndexSpec::new(IndexKind::Text, fields)),
        }
    }

    pub fn hashed(&mut self, field: impl Into<String>) -> SpecialIndexBuilder<'_> {
        SpecialIndexBuilder {
            spec: self.spec(IndexSpec::new(IndexKind::Hashed, field)),
        }
    }

    pub fn geo(&mut self, field: impl Into<String>) -> SpecialIndexBuilder<'_> {
        SpecialIndexBuilder {
            spec: self.spec(IndexSpec::new(IndexKind::Geo, field)),
        }
    }

    pub fn ttl(&mut self, field: impl Into<String>, seconds: u64) -> SpecialIndexBuilder<'_> {
        let mut spec = IndexSpec::new(IndexKind::Ttl, field);
        spec.ttl = Some(seconds);
        SpecialIndexBuilder { spec: self.spec(spec) }
    }

    /// Ej: `col.wildcard("meta.$**")`.
    pub fn wildcard(&mut self, path: impl Into<String>) -> SpecialIndexBuilder<'_> {
        SpecialIndexBuilder {
            spec: self.spec(IndexSpec::new(IndexKind::Wildcard, path)),
        }
    }

    // === Solo en alter_collection ===============================

    /// Renombra el campo en el esquema y en los documentos (`$rename`).
    pub fn rename_field(&mut self, from: impl Into<String>, to: impl Into<String>) {
        self.renames.push(RenameField {
            from: from.into(),
            to: to.into(),
            data: true,
        });
    }

    /// Renombra el campo solo en el esquema.
    pub fn rename_field_schema(&mut self, from: impl Into<String>, to: impl Into<String>) {
        self.renames.push(RenameField {
            from: from.into(),
            to: to.into(),
            data: false,
        });
    }

    /// Quita el campo del esquema. Con `unset_data` también hace `$unset` en los
    /// documentos (un rollback no recupera esos datos).
    pub fn drop_field(&mut self, name: impl Into<String>, unset_data: bool) {
        self.drops.push(DropField {
            name: name.into(),
            data: unset_data,
        });
    }

    /// Elimina un índice por nombre.
    pub fn drop_index(&mut self, name: impl Into<String>) {
        self.drop_indexes.push(DropIndex::Name(name.into()));
    }

    /// Elimina el índice de esos campos (`"status,-created_at"`).
    pub fn drop_index_on(&mut self, fields: impl Into<String>) {
        self.drop_indexes.push(DropIndex::On(fields.into()));
    }
}

fn prefix_fields(prefix: &str, fields: &str) -> String {
    fields
        .split(',')
        .map(str::trim)
        .map(|p| match p.strip_prefix('-') {
            Some(f) => format!("-{prefix}.{f}"),
            None => format!("{prefix}.{p}"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

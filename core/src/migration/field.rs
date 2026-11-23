//! Definición de campos (`FieldDef`, se guarda en `migration_schemas`) y los
//! builders tipados que devuelve el Blueprint (`col.string("x").len(120)`).
//!
//! Cada tipo tiene su propio builder (`Field<'_, kind::Str>`, `Field<'_, kind::Int>`...):
//! los modificadores comunes están en todos, y los propios de un tipo
//! (`full_text`, `ttl`, `geo`, `unique_items`...) solo en el suyo, así una
//! combinación inválida no compila.

use std::marker::PhantomData;

use mongodb::bson::Bson;
use mongodb::options::IndexOptions;
use serde::{Deserialize, Serialize};

use super::index::{IndexKind, IndexSpec, UniqueType};

// ─── Definición ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    ObjectId,
    String,
    Char,
    Text,
    Enum,
    Int,
    Double,
    Decimal,
    Boolean,
    Date,
    DateTime,
    Uuid,
    Binary,
    #[default]
    Json,
    Object,
    Array,
    Point,
}

/// Campo de un esquema.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FieldDef {
    pub name: String,
    pub kind: FieldKind,
    pub nullable: bool,
    pub optional: bool,
    /// string/char: longitud. int: bits (8, 16, 32, 64). decimal: precisión.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub len: Option<u32>,
    /// decimal: escala.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<u32>,
    pub unsigned: bool,
    /// strings/arrays: longitud o items mínimos. Números: valor mínimo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<Bson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<Bson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<Bson>>,
    pub unique_items: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Subcampos de un `object`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<FieldDef>,
    /// Elemento de un `array`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<FieldDef>>,

    /// Índice declarado en el campo. Se convierte en `IndexDef` al resolver.
    #[serde(skip)]
    pub(crate) index: Option<FieldIndex>,
    /// `.change()`: modifica un campo existente en `alter_collection`.
    #[serde(skip)]
    pub(crate) change: bool,
    /// Errores de uso del builder (ej. `desc()` sin índice).
    #[serde(skip)]
    pub(crate) errors: Vec<String>,
}

impl FieldDef {
    pub(crate) fn new(name: impl Into<String>, kind: FieldKind) -> Self {
        Self {
            name: name.into(),
            kind,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FieldIndex {
    pub kind: IndexKind,
    pub unique: Option<UniqueType>,
    pub desc: bool,
    pub name: Option<String>,
    pub options: Option<IndexOptions>,
    pub ttl: Option<u64>,
}

impl FieldIndex {
    pub fn to_spec(&self, path: &str) -> IndexSpec {
        IndexSpec {
            kind: self.kind,
            fields: path.to_string(),
            unique: self.unique.clone(),
            desc: self.desc,
            name: self.name.clone(),
            options: self.options.clone(),
            ttl: self.ttl,
        }
    }
}

/// Tipo de los elementos de `col.array(name, Item::..)`.
/// Para arrays de objetos usar `col.array_of(name, |b| ..)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    String,
    /// i32
    Int,
    /// i64
    Long,
    Double,
    Decimal,
    Boolean,
    Date,
    ObjectId,
    Uuid,
    Json,
}

impl Item {
    pub(crate) fn def(self) -> FieldDef {
        let (kind, len) = match self {
            Item::String => (FieldKind::Text, None),
            Item::Int => (FieldKind::Int, Some(32)),
            Item::Long => (FieldKind::Int, Some(64)),
            Item::Double => (FieldKind::Double, None),
            Item::Decimal => (FieldKind::Decimal, None),
            Item::Boolean => (FieldKind::Boolean, None),
            Item::Date => (FieldKind::DateTime, None),
            Item::ObjectId => (FieldKind::ObjectId, None),
            Item::Uuid => (FieldKind::Uuid, None),
            Item::Json => (FieldKind::Json, None),
        };
        FieldDef {
            len,
            ..FieldDef::new("", kind)
        }
    }
}

// ─── Builders ───────────────────────────────────────────────────────────────

/// Marcadores de tipo de los builders.
pub mod kind {
    pub struct ObjectId;
    pub struct Str;
    pub struct Char;
    pub struct Text;
    pub struct Enum;
    pub struct Int;
    pub struct Double;
    pub struct Decimal;
    pub struct Bool;
    pub struct Date;
    pub struct Uuid;
    pub struct Binary;
    pub struct Json;
    pub struct Object;
    pub struct Array;
    pub struct Point;
}

/// Tipos que admiten índice `hashed` (escalares: no arrays ni objetos).
pub trait Hashable {}
impl Hashable for kind::ObjectId {}
impl Hashable for kind::Str {}
impl Hashable for kind::Char {}
impl Hashable for kind::Text {}
impl Hashable for kind::Enum {}
impl Hashable for kind::Int {}
impl Hashable for kind::Double {}
impl Hashable for kind::Decimal {}
impl Hashable for kind::Bool {}
impl Hashable for kind::Date {}
impl Hashable for kind::Uuid {}
impl Hashable for kind::Binary {}

/// Tipos de texto: admiten `pattern` y `full_text`.
pub trait Textual {}
impl Textual for kind::Str {}
impl Textual for kind::Char {}
impl Textual for kind::Text {}

/// Builder de un campo. `K` es el tipo (ver [`kind`]).
pub struct Field<'a, K> {
    pub(crate) def: &'a mut FieldDef,
    _kind: PhantomData<K>,
}

impl<'a, K> Field<'a, K> {
    pub(crate) fn new(def: &'a mut FieldDef) -> Self {
        Self {
            def,
            _kind: PhantomData,
        }
    }

    fn set_index(self, kind: IndexKind, unique: Option<UniqueType>, ttl: Option<u64>) -> Self {
        if self.def.index.is_some() {
            let msg = format!(
                "campo [{}]: solo se permite un índice por campo, usa col.index(..) para más",
                self.def.name
            );
            self.def.errors.push(msg);
            return self;
        }
        self.def.index = Some(FieldIndex {
            kind,
            unique,
            desc: false,
            name: None,
            options: None,
            ttl,
        });
        self
    }

    fn with_index(self, method: &str, f: impl FnOnce(&mut FieldIndex)) -> Self {
        match self.def.index.as_mut() {
            Some(index) => f(index),
            None => {
                let msg = format!(
                    "campo [{}]: {method}() requiere un índice antes (index(), unique()...)",
                    self.def.name
                );
                self.def.errors.push(msg);
            }
        }
        self
    }

    // === Presencia ==============================================

    /// Admite `null`.
    pub fn nullable(self) -> Self {
        self.def.nullable = true;
        self
    }

    /// Admite que el campo no esté en el documento.
    pub fn optional(self) -> Self {
        self.def.optional = true;
        self
    }

    // === Validación común =======================================

    /// Valores permitidos (`enum` en el `$jsonSchema`).
    pub fn one_of<T: Into<Bson> + Clone>(self, values: &[T]) -> Self {
        self.def.one_of = Some(values.iter().cloned().map(Into::into).collect());
        self
    }

    pub fn description(self, description: impl Into<String>) -> Self {
        self.def.description = Some(description.into());
        self
    }

    /// En `alter_collection`: reemplaza la definición de un campo existente.
    pub fn change(self) -> Self {
        self.def.change = true;
        self
    }

    // === Índices ================================================

    /// Índice ascendente (1). Con `.desc()` queda descendente (-1).
    pub fn index(self) -> Self {
        self.set_index(IndexKind::Asc, None, None)
    }

    pub fn unique(self, unique: UniqueType) -> Self {
        self.set_index(IndexKind::Asc, Some(unique), None)
    }

    /// Hace descendente (-1) el `index()` / `unique()` del campo.
    pub fn desc(self) -> Self {
        self.with_index("desc", |i| i.desc = true)
    }

    pub fn index_name(self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.with_index("index_name", |i| i.name = Some(name))
    }

    pub fn index_options(self, options: IndexOptions) -> Self {
        self.with_index("index_options", |i| i.options = Some(options))
    }
}

impl<K: Hashable> Field<'_, K> {
    pub fn hashed(self) -> Self {
        self.set_index(IndexKind::Hashed, None, None)
    }
}

impl<K: Textual> Field<'_, K> {
    /// Expresión regular que debe cumplir el valor.
    pub fn pattern(self, regex: impl Into<String>) -> Self {
        self.def.pattern = Some(regex.into());
        self
    }

    /// Índice de texto (`"text"`).
    pub fn full_text(self) -> Self {
        self.set_index(IndexKind::Text, None, None)
    }
}

// === string / char / text =======================================

impl Field<'_, kind::Str> {
    /// Longitud máxima (por defecto 255).
    pub fn len(self, len: u32) -> Self {
        self.def.len = Some(len);
        self
    }

    /// Longitud mínima.
    pub fn min(self, min: u32) -> Self {
        self.def.min = Some(Bson::Int64(min as i64));
        self
    }

    /// Longitud máxima de validación. Con `len` gana la menor.
    pub fn max(self, max: u32) -> Self {
        self.def.max = Some(Bson::Int64(max as i64));
        self
    }
}

impl Field<'_, kind::Char> {
    /// Longitud fija (por defecto 255).
    pub fn len(self, len: u32) -> Self {
        self.def.len = Some(len);
        self
    }
}

impl Field<'_, kind::Text> {
    pub fn min(self, min: u32) -> Self {
        self.def.min = Some(Bson::Int64(min as i64));
        self
    }

    pub fn max(self, max: u32) -> Self {
        self.def.max = Some(Bson::Int64(max as i64));
        self
    }
}

// === números ====================================================

impl Field<'_, kind::Int> {
    /// Bits: 8, 16, 32 (por defecto) o 64.
    pub fn len(self, bits: u32) -> Self {
        self.def.len = Some(bits);
        self
    }

    pub fn min(self, min: i64) -> Self {
        self.def.min = Some(Bson::Int64(min));
        self
    }

    pub fn max(self, max: i64) -> Self {
        self.def.max = Some(Bson::Int64(max));
        self
    }

    /// Sin negativos. Con `len(32)` se guarda como `long` (así serializa `u32`).
    pub fn unsigned(self) -> Self {
        self.def.unsigned = true;
        self
    }
}

impl Field<'_, kind::Double> {
    pub fn min(self, min: f64) -> Self {
        self.def.min = Some(Bson::Double(min));
        self
    }

    pub fn max(self, max: f64) -> Self {
        self.def.max = Some(Bson::Double(max));
        self
    }

    pub fn unsigned(self) -> Self {
        self.def.unsigned = true;
        self
    }
}

impl Field<'_, kind::Decimal> {
    /// Precisión y escala. El `$jsonSchema` no las valida: quedan en el esquema guardado.
    pub fn len(self, precision: u32, scale: u32) -> Self {
        self.def.len = Some(precision);
        self.def.scale = Some(scale);
        self
    }

    pub fn min(self, min: f64) -> Self {
        self.def.min = Some(Bson::Double(min));
        self
    }

    pub fn max(self, max: f64) -> Self {
        self.def.max = Some(Bson::Double(max));
        self
    }

    pub fn unsigned(self) -> Self {
        self.def.unsigned = true;
        self
    }
}

// === fechas, arrays, geo ========================================

impl Field<'_, kind::Date> {
    /// Índice TTL: borra el documento `seconds` después de la fecha del campo.
    pub fn ttl(self, seconds: u64) -> Self {
        self.set_index(IndexKind::Ttl, None, Some(seconds))
    }
}

impl Field<'_, kind::Array> {
    /// Items mínimos.
    pub fn min(self, min: u32) -> Self {
        self.def.min = Some(Bson::Int64(min as i64));
        self
    }

    /// Items máximos.
    pub fn max(self, max: u32) -> Self {
        self.def.max = Some(Bson::Int64(max as i64));
        self
    }

    pub fn unique_items(self) -> Self {
        self.def.unique_items = true;
        self
    }
}

impl Field<'_, kind::Point> {
    /// Índice `2dsphere`.
    pub fn geo(self) -> Self {
        self.set_index(IndexKind::Geo, None, None)
    }
}

//! Validador de colección: `Validation` (lo que pide la migración),
//! `ValidationState` (lo que se guarda) y la generación del `$jsonSchema`.

use mongodb::bson::{Bson, Document, doc};
use mongodb::options::{ValidationAction, ValidationLevel};
use serde::{Deserialize, Serialize};

use super::field::{FieldDef, FieldKind};

/// Validador de la colección.
///
/// - `create_collection` sin `.validation(..)`: sin validador.
/// - `alter_collection` sin `.validation(..)`: quita el validador.
#[derive(Debug, Clone, PartialEq)]
pub enum Validation {
    /// `$jsonSchema` generado desde el Blueprint.
    Auto,
    /// `Auto` + este documento fusionado (properties por campo, required unido).
    /// Acepta `{ "$jsonSchema": {..} }` o el esquema directo.
    Add(Document),
    /// Este validador tal cual (como en el driver), ignora el Blueprint.
    Custom(Document),
    /// Solo en `alter_collection`: mantiene el modo anterior, regenerando la parte del Blueprint.
    Preserve,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ValidationCfg {
    pub validation: Option<Validation>,
    pub level: Option<ValidationLevel>,
    pub action: Option<ValidationAction>,
    pub additional_properties: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationMode {
    #[default]
    None,
    Auto,
    Add,
    Custom,
}

/// Validación guardada en cada versión de `migration_schemas`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ValidationState {
    pub mode: ValidationMode,
    /// Documento de `Add` / `Custom`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Document>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<ValidationLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<ValidationAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_properties: Option<bool>,
    /// Validador final aplicado a la colección.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validator: Option<Document>,
}

/// Calcula la validación de la nueva versión. `base` es la versión anterior
/// (solo en alter).
pub(crate) fn resolve_validation(
    cfg: &ValidationCfg,
    base: Option<&ValidationState>,
    fields: &[FieldDef],
    is_alter: bool,
) -> Result<ValidationState, String> {
    let (mode, extra, level, action, additional) = match &cfg.validation {
        None => return Ok(ValidationState::default()),
        Some(Validation::Preserve) => {
            if !is_alter {
                return Err("Validation::Preserve solo se usa en alter_collection".into());
            }
            let base = base.cloned().unwrap_or_default();
            if base.mode == ValidationMode::None {
                return Ok(ValidationState::default());
            }
            (
                base.mode,
                base.extra,
                cfg.level.clone().or(base.level),
                cfg.action.clone().or(base.action),
                cfg.additional_properties.or(base.additional_properties),
            )
        }
        Some(v) => {
            let (mode, extra) = match v {
                Validation::Auto => (ValidationMode::Auto, None),
                Validation::Add(d) => (ValidationMode::Add, Some(d.clone())),
                Validation::Custom(d) => (ValidationMode::Custom, Some(d.clone())),
                Validation::Preserve => unreachable!(),
            };
            (
                mode,
                extra,
                cfg.level.clone(),
                cfg.action.clone(),
                cfg.additional_properties,
            )
        }
    };

    let validator = match mode {
        ValidationMode::None => None,
        ValidationMode::Auto => Some(doc! { "$jsonSchema": json_schema(fields, additional) }),
        ValidationMode::Add => {
            let mut schema = json_schema(fields, additional);
            if let Some(extra) = &extra {
                let extra = match extra.get_document("$jsonSchema") {
                    Ok(inner) => inner,
                    Err(_) => extra,
                };
                merge_schema(&mut schema, extra);
            }
            Some(doc! { "$jsonSchema": schema })
        }
        ValidationMode::Custom => extra.clone(),
    };

    Ok(ValidationState {
        mode,
        extra,
        level,
        action,
        additional_properties: additional,
        validator,
    })
}

// ─── $jsonSchema ────────────────────────────────────────────────────────────

/// Longitud por defecto de `string` y `char`.
pub(crate) const DEFAULT_STRING_LEN: u32 = 255;

/// `$jsonSchema` de una colección (o de un objeto anidado).
pub(crate) fn json_schema(fields: &[FieldDef], additional: Option<bool>) -> Document {
    let mut schema = object_schema(fields, additional);
    // Con additionalProperties: false, `_id` tiene que estar declarado.
    if additional == Some(false) && !fields.iter().any(|f| f.name == "_id") {
        if let Ok(props) = schema.get_document_mut("properties") {
            props.insert("_id", doc! { "bsonType": "objectId" });
        }
    }
    schema
}

fn object_schema(fields: &[FieldDef], additional: Option<bool>) -> Document {
    let mut properties = Document::new();
    let mut required = Vec::new();
    for f in fields {
        properties.insert(f.name.clone(), field_schema(f, additional));
        if !f.optional {
            required.push(Bson::String(f.name.clone()));
        }
    }
    let mut schema = doc! { "bsonType": "object" };
    if !required.is_empty() {
        schema.insert("required", required);
    }
    schema.insert("properties", properties);
    if additional == Some(false) {
        schema.insert("additionalProperties", false);
    }
    schema
}

/// bsonType de un campo.
pub(crate) fn bson_type(def: &FieldDef) -> &'static str {
    match def.kind {
        FieldKind::ObjectId => "objectId",
        FieldKind::String | FieldKind::Char | FieldKind::Text | FieldKind::Enum => "string",
        FieldKind::Int => match (int_bits(def), def.unsigned) {
            (64, _) | (32, true) => "long",
            _ => "int",
        },
        FieldKind::Double => "double",
        FieldKind::Decimal => "decimal",
        FieldKind::Boolean => "bool",
        FieldKind::Date | FieldKind::DateTime => "date",
        FieldKind::Uuid | FieldKind::Binary => "binData",
        FieldKind::Json | FieldKind::Object | FieldKind::Point => "object",
        FieldKind::Array => "array",
    }
}

pub(crate) fn int_bits(def: &FieldDef) -> u32 {
    def.len.unwrap_or(32)
}

/// Límites reales de un entero de `bits` bits.
pub(crate) fn int_limits(bits: u32, unsigned: bool) -> (i128, i128) {
    if unsigned {
        (0, (1i128 << bits) - 1)
    } else {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    }
}

/// Límites que hay que escribir en el esquema porque BSON no los da con el tipo.
fn int_bounds(bits: u32, unsigned: bool) -> (Option<i64>, Option<i64>) {
    match (bits, unsigned) {
        (32, false) | (64, false) => (None, None),
        (64, true) => (Some(0), None),
        (b, u) => {
            let (lo, hi) = int_limits(b, u);
            (Some(lo as i64), Some(hi as i64))
        }
    }
}

/// Longitud máxima efectiva de un string: la menor entre `len` y `max`.
pub(crate) fn string_max_len(def: &FieldDef) -> Option<i64> {
    let max = def.max.as_ref().and_then(as_i64);
    match def.kind {
        FieldKind::String => {
            let len = def.len.unwrap_or(DEFAULT_STRING_LEN) as i64;
            Some(max.map_or(len, |m| m.min(len)))
        }
        FieldKind::Char => Some(def.len.unwrap_or(DEFAULT_STRING_LEN) as i64),
        FieldKind::Text => max,
        _ => None,
    }
}

fn field_schema(def: &FieldDef, additional: Option<bool>) -> Document {
    let t = bson_type(def);
    let mut s = match def.kind {
        FieldKind::Object => object_schema(&def.fields, additional),
        FieldKind::Point => doc! {
            "bsonType": "object",
            "required": ["type", "coordinates"],
            "properties": {
                "type": { "enum": ["Point"] },
                "coordinates": {
                    "bsonType": "array",
                    "minItems": 2,
                    "maxItems": 2,
                    "items": { "bsonType": "number" },
                },
            },
        },
        _ => doc! { "bsonType": t },
    };
    if def.nullable {
        s.insert("bsonType", vec![Bson::String(t.into()), Bson::String("null".into())]);
    }

    match def.kind {
        FieldKind::String | FieldKind::Text => {
            if let Some(max) = string_max_len(def) {
                s.insert("maxLength", max);
            }
            if let Some(min) = def.min.as_ref().and_then(as_i64) {
                s.insert("minLength", min);
            }
        }
        FieldKind::Char => {
            let len = def.len.unwrap_or(DEFAULT_STRING_LEN) as i64;
            s.insert("minLength", len);
            s.insert("maxLength", len);
        }
        FieldKind::Int => {
            let (lo, hi) = int_bounds(int_bits(def), def.unsigned);
            if let Some(min) = def.min.as_ref().and_then(as_i64).or(lo) {
                s.insert("minimum", min);
            }
            if let Some(max) = def.max.as_ref().and_then(as_i64).or(hi) {
                s.insert("maximum", max);
            }
        }
        FieldKind::Double | FieldKind::Decimal => {
            let lo = if def.unsigned { Some(0.0) } else { None };
            if let Some(min) = def.min.as_ref().and_then(as_f64).or(lo) {
                s.insert("minimum", min);
            }
            if let Some(max) = def.max.as_ref().and_then(as_f64) {
                s.insert("maximum", max);
            }
        }
        FieldKind::Array => {
            if let Some(min) = def.min.as_ref().and_then(as_i64) {
                s.insert("minItems", min);
            }
            if let Some(max) = def.max.as_ref().and_then(as_i64) {
                s.insert("maxItems", max);
            }
            if def.unique_items {
                s.insert("uniqueItems", true);
            }
            if let Some(items) = &def.items {
                s.insert("items", field_schema(items, additional));
            }
        }
        _ => {}
    }

    if let Some(pattern) = &def.pattern {
        s.insert("pattern", pattern.clone());
    }
    if let Some(values) = &def.one_of {
        let mut values = values.clone();
        if def.nullable && !values.contains(&Bson::Null) {
            values.push(Bson::Null);
        }
        s.insert("enum", values);
    }
    if let Some(description) = &def.description {
        s.insert("description", description.clone());
    }
    s
}

/// Fusiona `extra` en `schema`: `properties` por campo, `required` unido, el resto reemplaza.
fn merge_schema(schema: &mut Document, extra: &Document) {
    for (key, value) in extra {
        if key == "properties" {
            if let (Ok(props), Bson::Document(extra_props)) = (schema.get_document_mut("properties"), value) {
                for (name, prop) in extra_props {
                    match (props.get_document_mut(name), prop) {
                        (Ok(current), Bson::Document(extra_prop)) => {
                            for (k, v) in extra_prop {
                                current.insert(k.clone(), v.clone());
                            }
                        }
                        _ => {
                            props.insert(name.clone(), prop.clone());
                        }
                    }
                }
                continue;
            }
        }
        if key == "required" {
            if let (Ok(required), Bson::Array(extra_required)) = (schema.get_array_mut("required"), value) {
                for r in extra_required {
                    if !required.contains(r) {
                        required.push(r.clone());
                    }
                }
                continue;
            }
        }
        schema.insert(key.clone(), value.clone());
    }
}

pub(crate) fn as_i64(b: &Bson) -> Option<i64> {
    match b {
        Bson::Int32(n) => Some(*n as i64),
        Bson::Int64(n) => Some(*n),
        Bson::Double(n) => Some(*n as i64),
        _ => None,
    }
}

pub(crate) fn as_f64(b: &Bson) -> Option<f64> {
    match b {
        Bson::Int32(n) => Some(*n as f64),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(n) => Some(*n),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::blueprint::Blueprint;
    use crate::migration::field::Item;

    fn fields(f: impl FnOnce(&mut Blueprint)) -> Vec<FieldDef> {
        Blueprint::build(f).fields
    }

    #[test]
    fn esquema_auto() {
        let fs = fields(|col| {
            col.id();
            col.string("name").len(120).max(100).min(2);
            col.string("phone").optional().nullable();
            col.int("age").len(8).unsigned();
            col.int("count").len(32).unsigned();
            col.enum_("status", &["a", "b"]).nullable();
            col.array("tags", Item::String).min(1).unique_items();
            col.object("profile", |p| {
                p.text("bio").optional();
            });
        });
        let s = json_schema(&fs, None);
        let props = s.get_document("properties").unwrap();

        let name = props.get_document("name").unwrap();
        assert_eq!(name.get_i64("maxLength"), Ok(100));
        assert_eq!(name.get_i64("minLength"), Ok(2));

        let required = s.get_array("required").unwrap();
        assert!(required.contains(&Bson::String("name".into())));
        assert!(!required.contains(&Bson::String("phone".into())));

        let phone = props.get_document("phone").unwrap();
        assert_eq!(phone.get_array("bsonType").unwrap().len(), 2);

        let age = props.get_document("age").unwrap();
        assert_eq!(age.get_str("bsonType"), Ok("int"));
        assert_eq!(age.get_i64("minimum"), Ok(0));
        assert_eq!(age.get_i64("maximum"), Ok(255));

        assert_eq!(props.get_document("count").unwrap().get_str("bsonType"), Ok("long"));

        let status = props.get_document("status").unwrap();
        assert!(status.get_array("enum").unwrap().contains(&Bson::Null));

        let tags = props.get_document("tags").unwrap();
        assert_eq!(tags.get_bool("uniqueItems"), Ok(true));
        assert_eq!(tags.get_document("items").unwrap().get_str("bsonType"), Ok("string"));

        let profile = props.get_document("profile").unwrap();
        assert!(profile.get_document("properties").unwrap().contains_key("bio"));
    }

    #[test]
    fn add_fusiona_y_preserve() {
        let fs = fields(|col| {
            col.string("email");
        });
        let cfg = ValidationCfg {
            validation: Some(Validation::Add(doc! {
                "$jsonSchema": { "properties": { "email": { "pattern": "@" } }, "required": ["extra"] }
            })),
            ..Default::default()
        };
        let state = resolve_validation(&cfg, None, &fs, false).unwrap();
        let schema = state.validator.as_ref().unwrap().get_document("$jsonSchema").unwrap();
        let email = schema
            .get_document("properties")
            .unwrap()
            .get_document("email")
            .unwrap();
        assert_eq!(email.get_str("pattern"), Ok("@"));
        assert_eq!(email.get_str("bsonType"), Ok("string"));
        assert_eq!(schema.get_array("required").unwrap().len(), 2);

        // Preserve mantiene Add + extra y regenera con los campos nuevos.
        let fs2 = fields(|col| {
            col.string("email");
            col.string("name");
        });
        let preserve = ValidationCfg {
            validation: Some(Validation::Preserve),
            ..Default::default()
        };
        let next = resolve_validation(&preserve, Some(&state), &fs2, true).unwrap();
        assert_eq!(next.mode, ValidationMode::Add);
        let schema = next.validator.as_ref().unwrap().get_document("$jsonSchema").unwrap();
        assert!(schema.get_document("properties").unwrap().contains_key("name"));

        // Preserve en create es error; sin validation, sin validador.
        assert!(resolve_validation(&preserve, None, &fs, false).is_err());
        let none = resolve_validation(&ValidationCfg::default(), Some(&state), &fs, true).unwrap();
        assert!(none.validator.is_none());
    }
}

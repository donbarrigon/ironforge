//! Índices: tipos públicos (`UniqueType`, builders) y la resolución de una
//! definición (`"status,-created_at"`) a keys + opciones del driver.

use std::time::Duration;

use mongodb::IndexModel;
use mongodb::bson::{Bson, Document, from_document, to_document};
use mongodb::options::IndexOptions;
use serde::{Deserialize, Serialize};

// ─── Tipos públicos ─────────────────────────────────────────────────────────

/// Tipo de índice único.
#[derive(Debug, Clone, PartialEq)]
pub enum UniqueType {
    /// Único en todos los documentos (un campo ausente cuenta como `null`).
    Normal,
    /// Único, ignorando los documentos que no tienen el campo.
    Sparse,
    /// Único solo en los documentos que cumplen el filtro (`partialFilterExpression`).
    Partial(Document),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexKind {
    /// `index` / `unique`: 1 o -1.
    Asc,
    Text,
    Hashed,
    Geo,
    Ttl,
    Wildcard,
}

/// Índice declarado en un Blueprint, antes de resolverse.
#[derive(Debug, Clone)]
pub(crate) struct IndexSpec {
    pub kind: IndexKind,
    /// Campos separados por coma. `-` al inicio = descendente (solo `Asc`).
    pub fields: String,
    pub unique: Option<UniqueType>,
    pub desc: bool,
    pub name: Option<String>,
    pub options: Option<IndexOptions>,
    pub ttl: Option<u64>,
}

impl IndexSpec {
    pub fn new(kind: IndexKind, fields: impl Into<String>) -> Self {
        Self {
            kind,
            fields: fields.into(),
            unique: None,
            desc: false,
            name: None,
            options: None,
            ttl: None,
        }
    }

    /// Campos sin el `-` de dirección.
    pub fn paths(&self) -> Vec<String> {
        self.fields
            .split(',')
            .map(|p| p.trim().trim_start_matches('-').to_string())
            .filter(|p| !p.is_empty())
            .collect()
    }
}

/// Índice resuelto, tal como se guarda en `migration_schemas`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexDef {
    pub name: String,
    pub keys: Document,
    /// `IndexOptions` del driver serializado (incluye `name`).
    #[serde(default)]
    pub options: Document,
}

impl IndexDef {
    pub(crate) fn model(&self) -> Result<IndexModel, String> {
        let options: IndexOptions = from_document(self.options.clone())
            .map_err(|e| format!("índice [{}]: opciones inválidas: {e}", self.name))?;
        Ok(IndexModel::builder().keys(self.keys.clone()).options(options).build())
    }

    pub(crate) fn is_text(&self) -> bool {
        self.keys.values().any(|v| v.as_str() == Some("text"))
    }

    /// true si el índice usa `path` o un subcampo de `path`.
    pub(crate) fn uses(&self, path: &str) -> bool {
        let nested = format!("{path}.");
        self.keys.keys().any(|k| k == path || k.starts_with(&nested))
    }
}

// ─── Builders ───────────────────────────────────────────────────────────────

/// Builder de `col.index(..)` / `col.unique(..)`.
pub struct IndexBuilder<'a> {
    pub(crate) spec: &'a mut IndexSpec,
}

impl IndexBuilder<'_> {
    /// Descendente (-1). Solo en índices de un campo y sin `-` en el nombre.
    pub fn desc(self) -> Self {
        self.spec.desc = true;
        self
    }

    pub fn name(self, name: impl Into<String>) -> Self {
        self.spec.name = Some(name.into());
        self
    }

    /// Opciones del driver. `name`, `unique`, `sparse` y `partialFilterExpression`
    /// que se definan con los métodos del builder tienen prioridad.
    pub fn options(self, options: IndexOptions) -> Self {
        self.spec.options = Some(options);
        self
    }
}

/// Builder de `full_text`, `hashed`, `geo`, `ttl` y `wildcard` (no tienen dirección).
pub struct SpecialIndexBuilder<'a> {
    pub(crate) spec: &'a mut IndexSpec,
}

impl SpecialIndexBuilder<'_> {
    pub fn name(self, name: impl Into<String>) -> Self {
        self.spec.name = Some(name.into());
        self
    }

    pub fn options(self, options: IndexOptions) -> Self {
        self.spec.options = Some(options);
        self
    }
}

// ─── Resolución ─────────────────────────────────────────────────────────────

/// Convierte la definición en keys + opciones, con el nombre determinista
/// estilo Mongo (`status_1_created_at_-1`) salvo que se indique otro.
pub(crate) fn resolve(spec: &IndexSpec) -> Result<IndexDef, String> {
    let label = &spec.fields;
    let parts: Vec<&str> = spec.fields.split(',').map(str::trim).collect();

    if parts
        .iter()
        .any(|p| p.is_empty() || p.trim_start_matches('-').is_empty())
    {
        return Err(format!("índice [{label}]: lista de campos inválida"));
    }
    let has_minus = parts.iter().any(|p| p.starts_with('-'));
    if spec.desc && spec.kind != IndexKind::Asc {
        return Err(format!("índice [{label}]: desc() solo aplica a index y unique"));
    }
    if spec.desc && parts.len() > 1 {
        return Err(format!(
            "índice [{label}]: desc() solo en índices de un campo, en compuestos usa '-' por campo"
        ));
    }
    if spec.desc && has_minus {
        return Err(format!("índice [{label}]: no combines '-' con desc()"));
    }
    if has_minus && spec.kind != IndexKind::Asc {
        return Err(format!("índice [{label}]: '-' solo aplica a index y unique"));
    }
    if matches!(spec.kind, IndexKind::Hashed | IndexKind::Ttl | IndexKind::Wildcard) && parts.len() != 1 {
        return Err(format!(
            "índice [{label}]: hashed, ttl y wildcard admiten un solo campo"
        ));
    }

    let mut keys = Document::new();
    let mut name_parts = Vec::with_capacity(parts.len());
    for part in parts {
        let (field, desc) = match part.strip_prefix('-') {
            Some(f) => (f, true),
            None => (part, spec.desc),
        };
        if field.starts_with('-') {
            return Err(format!("índice [{label}]: campo inválido [{part}]"));
        }
        if keys.contains_key(field) {
            return Err(format!("índice [{label}]: campo repetido [{field}]"));
        }
        let value = match spec.kind {
            IndexKind::Asc if desc => Bson::Int32(-1),
            IndexKind::Asc | IndexKind::Ttl | IndexKind::Wildcard => Bson::Int32(1),
            IndexKind::Text => Bson::String("text".into()),
            IndexKind::Hashed => Bson::String("hashed".into()),
            IndexKind::Geo => Bson::String("2dsphere".into()),
        };
        name_parts.push(format!("{field}_{}", key_suffix(&value)));
        keys.insert(field, value);
    }

    let mut options = spec.options.clone().unwrap_or_default();
    let name = spec
        .name
        .clone()
        .or_else(|| options.name.clone())
        .unwrap_or_else(|| name_parts.join("_"));
    options.name = Some(name.clone());
    match &spec.unique {
        Some(UniqueType::Normal) => options.unique = Some(true),
        Some(UniqueType::Sparse) => {
            options.unique = Some(true);
            options.sparse = Some(true);
        }
        Some(UniqueType::Partial(filter)) => {
            options.unique = Some(true);
            options.partial_filter_expression = Some(filter.clone());
        }
        None => {}
    }
    if let Some(seconds) = spec.ttl {
        options.expire_after = Some(Duration::from_secs(seconds));
    }

    let options = to_document(&options).map_err(|e| format!("índice [{label}]: opciones inválidas: {e}"))?;
    Ok(IndexDef { name, keys, options })
}

/// Busca el índice de `drop_index_on("a,-b")`: mismos campos, en el mismo orden
/// y, en los de `index`/`unique`, con la misma dirección.
pub(crate) fn find_on(indexes: &[IndexDef], fields: &str) -> Option<usize> {
    let parts: Vec<(&str, bool)> = fields
        .split(',')
        .map(str::trim)
        .map(|p| match p.strip_prefix('-') {
            Some(f) => (f, true),
            None => (p, false),
        })
        .collect();

    indexes.iter().position(|idx| {
        idx.keys.len() == parts.len()
            && idx.keys.iter().zip(&parts).all(|((key, value), (field, desc))| {
                key == field
                    && match numeric(value) {
                        Some(n) => (n < 0.0) == *desc,
                        None => !desc,
                    }
            })
    })
}

fn key_suffix(value: &Bson) -> String {
    match value {
        Bson::String(s) => s.clone(),
        Bson::Int32(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn numeric(value: &Bson) -> Option<f64> {
    match value {
        Bson::Int32(n) => Some(*n as f64),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(n) => Some(*n),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::doc;

    fn spec(kind: IndexKind, fields: &str) -> IndexSpec {
        IndexSpec::new(kind, fields)
    }

    #[test]
    fn nombres_y_keys() {
        let def = resolve(&spec(IndexKind::Asc, "status,-created_at")).unwrap();
        assert_eq!(def.name, "status_1_created_at_-1");
        assert_eq!(def.keys, doc! { "status": 1, "created_at": -1 });

        let def = resolve(&spec(IndexKind::Text, "title,body")).unwrap();
        assert_eq!(def.name, "title_text_body_text");

        let def = resolve(&spec(IndexKind::Geo, "address.location")).unwrap();
        assert_eq!(def.name, "address.location_2dsphere");
    }

    #[test]
    fn desc_reglas() {
        let mut s = spec(IndexKind::Asc, "created_at");
        s.desc = true;
        assert_eq!(resolve(&s).unwrap().name, "created_at_-1");

        let mut s = spec(IndexKind::Asc, "a,b");
        s.desc = true;
        assert!(resolve(&s).is_err());

        let mut s = spec(IndexKind::Asc, "-a");
        s.desc = true;
        assert!(resolve(&s).is_err());

        assert!(resolve(&spec(IndexKind::Text, "-a")).is_err());
        assert!(resolve(&spec(IndexKind::Hashed, "a,b")).is_err());
    }

    #[test]
    fn unique_y_ttl() {
        let mut s = spec(IndexKind::Asc, "phone");
        s.unique = Some(UniqueType::Sparse);
        let def = resolve(&s).unwrap();
        assert_eq!(def.options.get_bool("unique"), Ok(true));
        assert_eq!(def.options.get_bool("sparse"), Ok(true));

        let mut s = spec(IndexKind::Ttl, "expires_at");
        s.ttl = Some(3600);
        let def = resolve(&s).unwrap();
        assert!(def.options.contains_key("expireAfterSeconds"));
        assert!(def.model().is_ok());
    }

    #[test]
    fn buscar_por_campos() {
        let a = resolve(&spec(IndexKind::Asc, "status,-created_at")).unwrap();
        let b = resolve(&spec(IndexKind::Text, "title,body")).unwrap();
        let list = vec![a, b];
        assert_eq!(find_on(&list, "status,-created_at"), Some(0));
        assert_eq!(find_on(&list, "status,created_at"), None);
        assert_eq!(find_on(&list, "title,body"), Some(1));
    }
}

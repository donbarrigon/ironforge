//! Modelos de las colecciones del sistema: `migrations`, `migration_schemas` y
//! `migration_seeds` (nombres configurables en `env().db`).

use mongodb::bson::DateTime;
use mongodb::bson::oid::ObjectId;
use serde::{Deserialize, Serialize};

use super::blueprint::{DropField, RenameField};
use super::field::FieldDef;
use super::index::IndexDef;
use super::validation::ValidationState;
use crate::db::mongo_model::ODModel;
use crate::env;

/// Operación registrada en el historial de migraciones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationOp {
    #[default]
    Up,
    Down,
}

/// Una operación (`up` o `down`) de una migración. `migrations` es un log
/// append-only: el estado de una migración es su último registro. Solo
/// `fresh` borra registros.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationRecord {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub migration_id: String,
    #[serde(default)]
    pub op: MigrationOp,
    /// Batch del comando que corrió la operación.
    pub batch: i64,
    /// Orden global de las operaciones (creciente).
    #[serde(default)]
    pub seq: i64,
    pub ran_at: DateTime,
}

impl ODModel for MigrationRecord {
    fn coll_name() -> &'static str {
        env().db.migrations_collection.as_str()
    }

    fn get_id(&self) -> Option<ObjectId> {
        self.id
    }

    fn set_id(&mut self, id: ObjectId) {
        self.id = Some(id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaOpKind {
    Create,
    Alter,
    Rename,
    Drop,
}

/// Una versión del esquema de una colección. La versión actual es la de mayor
/// `version`; `revert` la borra y vuelve a aplicar la anterior.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaVersion {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub collection: String,
    pub migration_id: String,
    pub batch: i64,
    pub version: i64,
    pub op: SchemaOpKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<String>,
    #[serde(default)]
    pub fields: Vec<FieldDef>,
    #[serde(default)]
    pub indexes: Vec<IndexDef>,
    #[serde(default)]
    pub validation: ValidationState,
    /// `rename_field` de esta versión (los que tienen `data` se deshacen en `revert`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed_fields: Vec<RenameField>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_fields: Vec<DropField>,
    pub created_at: DateTime,
}

impl ODModel for SchemaVersion {
    fn coll_name() -> &'static str {
        env().db.migration_schemas_collection.as_str()
    }

    fn get_id(&self) -> Option<ObjectId> {
        self.id
    }

    fn set_id(&mut self, id: ObjectId) {
        self.id = Some(id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedResult {
    Ok,
    Error,
}

/// Último resultado de un seed. `ok` no vuelve a correr; `error` sí.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedRecord {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub seed_id: String,
    pub status: SeedResult,
    /// Mensaje del último fallo (`None` si terminó bien).
    #[serde(default)]
    pub error: Option<String>,
    /// Veces que se ha corrido (bien o mal).
    #[serde(default)]
    pub attempts: i64,
    pub ran_at: DateTime,
}

impl ODModel for SeedRecord {
    fn coll_name() -> &'static str {
        env().db.migration_seeds_collection.as_str()
    }

    fn get_id(&self) -> Option<ObjectId> {
        self.id
    }

    fn set_id(&mut self, id: ObjectId) {
        self.id = Some(id);
    }
}

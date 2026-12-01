//! Atajos sobre una colección por nombre, sin modelo. Útiles en seeds,
//! migraciones de datos y scripts.
//!
//! ```ignore
//! use ironforge::db::{insert_one, update_one, delete_many};
//!
//! insert_one("roles", doc! { "name": "admin", "permissions": ["*"] }).await?;
//! update_one("roles", doc! { "name": "admin" }, doc! { "label": "Administrador" }).await?;
//! delete_many("tokens", doc! { "expires_at": { "$lt": DateTime::now() } }).await?;
//! ```
//!
//! En `update_*`, si `update` no trae operadores (`$set`, `$inc`, ...), se
//! envuelve en `$set`.

use mongodb::{
    bson::{Document, doc},
    results::{DeleteResult, InsertManyResult, InsertOneResult, UpdateResult},
};
use serde_json::json;

use crate::{ForgeError, db::mongo_odm::odm, log};

pub async fn insert_one(coll_name: &str, document: Document) -> Result<InsertOneResult, ForgeError> {
    odm()?
        .coll::<Document>(coll_name)
        .insert_one(document)
        .await
        .map_err(|e| driver_error("insert_one", coll_name, e))
}

pub async fn insert_many(coll_name: &str, documents: Vec<Document>) -> Result<InsertManyResult, ForgeError> {
    odm()?
        .coll::<Document>(coll_name)
        .insert_many(documents)
        .await
        .map_err(|e| driver_error("insert_many", coll_name, e))
}

pub async fn update_one(coll_name: &str, filter: Document, update: Document) -> Result<UpdateResult, ForgeError> {
    odm()?
        .coll::<Document>(coll_name)
        .update_one(filter, with_operator(update))
        .await
        .map_err(|e| driver_error("update_one", coll_name, e))
}

pub async fn update_many(coll_name: &str, filter: Document, update: Document) -> Result<UpdateResult, ForgeError> {
    odm()?
        .coll::<Document>(coll_name)
        .update_many(filter, with_operator(update))
        .await
        .map_err(|e| driver_error("update_many", coll_name, e))
}

pub async fn delete_one(coll_name: &str, filter: Document) -> Result<DeleteResult, ForgeError> {
    odm()?
        .coll::<Document>(coll_name)
        .delete_one(filter)
        .await
        .map_err(|e| driver_error("delete_one", coll_name, e))
}

pub async fn delete_many(coll_name: &str, filter: Document) -> Result<DeleteResult, ForgeError> {
    odm()?
        .coll::<Document>(coll_name)
        .delete_many(filter)
        .await
        .map_err(|e| driver_error("delete_many", coll_name, e))
}

/// `{ name: "x" }` → `{ $set: { name: "x" } }`; si ya trae operadores, igual.
fn with_operator(update: Document) -> Document {
    if update.keys().next().is_some_and(|k| k.starts_with('$')) {
        update
    } else {
        doc! { "$set": update }
    }
}

fn driver_error(func: &str, coll_name: &str, e: mongodb::error::Error) -> ForgeError {
    let msg = format!("Failed to {func} in {coll_name}");
    log::error(
        &msg,
        Some(json!({ "mod": format!("db::{func}"), "error": e.to_string() })),
    );
    ForgeError::internal().message(msg).caused_by(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envuelve_en_set_solo_sin_operadores() {
        assert_eq!(with_operator(doc! { "a": 1 }), doc! { "$set": { "a": 1 } });
        assert_eq!(with_operator(doc! { "$inc": { "a": 1 } }), doc! { "$inc": { "a": 1 } });
    }
}
